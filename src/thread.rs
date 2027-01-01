//! A conversation with an agent: the transcript, approval cards, and the prompt box.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
};

use gpui_kit::base::{h_flex, v_flex};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
    message_scroller::{MessageScroller, MessageScrollerState},
    text::{TextView, TextViewState},
};
use gpui_kit::{TestSupportExt as _, prelude::FluentBuilder as _, *};
use serde_json::Value;

use crate::activity;
use crate::agent::{
    AgentEvent, AgentKind, AgentSession, Decision, ElicitAction, PermissionMode, PermissionRequest, ScriptedAgent,
    ScriptedCall,
    acp::{AcpOptions, AcpSession},
    claude::{self, ClaudeSession, SessionOptions},
};
use crate::attention::{AttentionKind, one_line};
use crate::md_link;
use crate::overview::{self, Overview};
use crate::side_question::SideQuestion;
use crate::store::{Record, TranscriptWriter};
use crate::summary::{self, SummaryCard};
use crate::tool_card::{self, ToolStatus};

mod elicitation;
pub(crate) mod find;
mod questions;
use elicitation::ElicitationCard;
use questions::QuestionCard;
pub use questions::bindings as question_bindings;

/// The key context of a thread, for the shortcuts that move through its messages.
pub const CONTEXT: &str = "Thread";
/// Added to the thread's key context while a tool permission request is waiting for an answer.
const PERMISSION_CONTEXT: &str = "PermissionPending";
/// While a plan waits for an answer.
const PLAN_CONTEXT: &str = "PlanPending";
/// While the keyboard is on a tool card.
const CARD_CONTEXT: &str = "ToolCardPicked";
/// Added to the thread's key context while a message sent during a turn waits for the agent.
const WAITING_CONTEXT: &str = "MessageWaiting";

gpui_kit::actions!(
    thread,
    [
        FirstMessage,
        PreviousMessage,
        NextMessage,
        LastMessage,
        FindNext,
        FindPrevious,
        ApprovePermission,
        DeclinePermission,
        CancelPermission,
        ApprovePermissionForSession,
        GiveReason,
        StartPlanAccepting,
        StartPlanAsking,
        KeepPlanning,
        PreviousCard,
        NextCard,
        FoldCard,
        OpenCard,
        QuoteCard,
        ScrollCardUp,
        ScrollCardDown,
        LeaveCard,
        SendWaitingNow,
        Rewind,
        TurnChanges,
    ]
);

/// Ctrl+Enter sends the oldest waiting message now. Bound in `MessageWaiting` (and
/// `MessageWaiting > Input`, so it works from the prompt box) only while one waits. Up in an
/// empty prompt box takes the newest back to edit; the prompt box's own handler does that.
pub fn waiting_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("ctrl-enter", SendWaitingNow, Some(WAITING_CONTEXT)),
        KeyBinding::new("ctrl-enter", SendWaitingNow, Some("MessageWaiting > Input")),
    ]
}

/// Keys for a waiting tool permission card: Ctrl+Y approves, Ctrl+Shift+Y for the whole session,
/// Ctrl+N declines, Alt+R goes to the reason, Escape cancels the turn. Bound in `PermissionPending` (and `PermissionPending > Input` so they beat Input's own
/// Redo and Escape while a request waits, without touching them at any other time or in terminals).
pub fn permission_bindings() -> Vec<KeyBinding> {
    let ctx = Some(PERMISSION_CONTEXT);
    let input_ctx = Some("PermissionPending > Input");
    vec![
        KeyBinding::new("ctrl-y", ApprovePermission, ctx),
        KeyBinding::new("ctrl-y", ApprovePermission, input_ctx),
        KeyBinding::new("ctrl-n", DeclinePermission, ctx),
        KeyBinding::new("escape", CancelPermission, ctx),
        KeyBinding::new("escape", CancelPermission, input_ctx),
        KeyBinding::new("ctrl-shift-y", ApprovePermissionForSession, ctx),
        KeyBinding::new("alt-r", GiveReason, ctx),
    ]
}

/// Keys for a plan waiting for an answer. Not a permission's, so that approving one command after
/// another can't start a plan unread.
pub fn plan_bindings() -> Vec<KeyBinding> {
    let ctx = Some(PLAN_CONTEXT);
    vec![
        KeyBinding::new("alt-1", StartPlanAccepting, ctx),
        KeyBinding::new("alt-2", StartPlanAsking, ctx),
        KeyBinding::new("alt-3", KeepPlanning, ctx),
        KeyBinding::new("alt-r", GiveReason, ctx),
    ]
}

/// Keys for the tool card picked with Alt+PageUp and Alt+PageDown. The keyboard stays in the
/// prompt box, and typing there lets the card go, so Enter sends again. Bound after the others
/// that share a key: Escape leaves the card before it cancels anything.
pub fn card_bindings() -> Vec<KeyBinding> {
    [Some(CARD_CONTEXT), Some("ToolCardPicked > Input")]
        .into_iter()
        .flat_map(|ctx| {
            [
                KeyBinding::new("enter", FoldCard, ctx),
                KeyBinding::new("ctrl-enter", OpenCard, ctx),
                KeyBinding::new("alt-enter", QuoteCard, ctx),
                KeyBinding::new("pageup", ScrollCardUp, ctx),
                KeyBinding::new("pagedown", ScrollCardDown, ctx),
                KeyBinding::new("escape", LeaveCard, ctx),
            ]
        })
        .collect()
}

/// The menus under the prompt box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerMenu {
    Account,
    Mode,
    Model,
}

/// A button's label with its key beside it.
fn with_key(label: &'static str, key: &'static str, color: Hsla) -> Div {
    h_flex().items_center().gap_1p5().child(label).child(div().text_xs().text_color(color).child(key))
}

/// How long a message's label in the message navigator may be.
const MESSAGE_LABEL: usize = 30;
/// The list of the user's messages the navigator opens: its width, and how long each line may be.
const MESSAGE_MENU_WIDTH: f32 = 520.0;
const MESSAGE_MENU_LINE: usize = 72;

/// Whether a tool call is the agent keeping the overview, which is no part of the conversation.
pub(crate) fn is_overview_call(name: &str, input: &Value) -> bool {
    matches!(name, "overview_update" | "mcp__tj__overview_update" | "tj/overview_update" | "tj.overview_update")
        || (input["server"] == "tj" && input["tool"] == "overview_update")
}

/// A message on one line of at most `max` characters; one with only images says so.
fn message_line(text: &str, max: usize) -> String {
    match one_line(text, max) {
        line if line.is_empty() => "Image".to_string(),
        line => line,
    }
}

/// How long the line in a notification about the thread may be.
const NEEDS_YOU_DETAIL: usize = 180;

/// Coalesce streamed text deltas so rapid token chunks don't
/// re-linkify Markdown and redraw the view dozens of times a second.
const STREAM_FLUSH: std::time::Duration = std::time::Duration::from_millis(83);

/// Drain events from an agent process into `ThreadView`, batching queued bursts and pacing
/// consecutive [`AgentEvent::TextDelta`] chunks at [`STREAM_FLUSH`]. Any non-text event flushes
/// buffered text immediately so ordering is preserved.
async fn pump_events(this: WeakEntity<ThreadView>, events: smol::channel::Receiver<AgentEvent>, cx: &mut AsyncApp) {
    let mut pending_text = String::new();
    let mut last_flush: Option<std::time::Instant> = None;

    let flush = |pending: &mut String,
                 last_flush: &mut Option<std::time::Instant>,
                 this: &WeakEntity<ThreadView>,
                 cx: &mut AsyncApp|
     -> bool {
        if pending.is_empty() {
            return true;
        }
        let text = std::mem::take(pending);
        *last_flush = Some(cx.background_executor().now());
        this.update(cx, |t: &mut ThreadView, cx| t.handle(AgentEvent::TextDelta(text), cx)).is_ok()
    };

    loop {
        let first = if pending_text.is_empty() {
            match events.recv().await {
                Ok(event) => Some(event),
                Err(_) => break,
            }
        } else {
            let elapsed = last_flush
                .map(|at| cx.background_executor().now().saturating_duration_since(at))
                .unwrap_or(STREAM_FLUSH);
            let wait = STREAM_FLUSH.saturating_sub(elapsed);
            if wait.is_zero() {
                if !flush(&mut pending_text, &mut last_flush, &this, cx) {
                    break;
                }
                continue;
            }
            let next_event = async { Some(events.recv().await) };
            let timer = async {
                cx.background_executor().timer(wait).await;
                None
            };
            match smol::future::race(next_event, timer).await {
                Some(Ok(event)) => Some(event),
                Some(Err(_)) => {
                    let _ = flush(&mut pending_text, &mut last_flush, &this, cx);
                    break;
                }
                None => {
                    if !flush(&mut pending_text, &mut last_flush, &this, cx) {
                        break;
                    }
                    continue;
                }
            }
        };

        let Some(first) = first else { continue };
        let mut batch = vec![first];
        while let Ok(more) = events.try_recv() {
            batch.push(more);
        }
        let mut closed = false;
        for event in batch {
            match event {
                AgentEvent::TextDelta(text) => pending_text.push_str(&text),
                other => {
                    if !flush(&mut pending_text, &mut last_flush, &this, cx) {
                        closed = true;
                        break;
                    }
                    if this.update(cx, |t: &mut ThreadView, cx| t.handle(other, cx)).is_err() {
                        closed = true;
                        break;
                    }
                }
            }
        }
        if closed {
            break;
        }
        let due =
            last_flush.is_none_or(|at| cx.background_executor().now().saturating_duration_since(at) >= STREAM_FLUSH);
        if !pending_text.is_empty() && due && !flush(&mut pending_text, &mut last_flush, &this, cx) {
            break;
        }
    }
}

/// Tells the workspace something it saves or shows has changed (title, session, status, ...).
pub struct ThreadChanged;

impl EventEmitter<ThreadChanged> for ThreadView {}

/// The user sent the thread a message, so it moves to the top of its project.
pub struct ThreadSent;

impl EventEmitter<ThreadSent> for ThreadView {}

/// The agent wants the user: it asked something, wants approval, has a plan, or finished its
/// turn. Only sent live, never while a transcript is replayed.
pub struct ThreadNeedsYou {
    pub kind: AttentionKind,
    pub detail: String,
}

impl EventEmitter<ThreadNeedsYou> for ThreadView {}

/// A shell command opened pull requests (`gh pr create` printed their links), for the project's
/// PRs tab. Only sent live, never while a transcript is replayed.
pub struct ThreadOpenedPrs {
    pub urls: Vec<String>,
    /// The folder the command ran in, when it said (`cd /path && gh pr create`).
    pub folder: Option<std::path::PathBuf>,
}

impl EventEmitter<ThreadOpenedPrs> for ThreadView {}

/// The agent is about to edit a file, or has. Only sent live, never while a transcript is
/// replayed.
pub struct ThreadEdited {
    /// The tool call.
    pub call: String,
    /// As the agent gave it: relative to the project's folder, or absolute.
    pub path: String,
    pub done: bool,
}

impl EventEmitter<ThreadEdited> for ThreadView {}

/// The file a tool call edits.
fn edited_file<'a>(name: &str, input: &'a Value) -> Option<&'a str> {
    matches!(name, "Write" | "Edit" | "MultiEdit" | "NotebookEdit")
        .then(|| input.get("file_path").or(input.get("notebook_path")).and_then(Value::as_str))?
}

/// Something the composer's menus ask the workspace to do.
#[derive(Clone, Debug, PartialEq)]
pub enum ThreadAction {
    Council(crate::council::Kind, String),
    SwitchAccount(String),
    /// Run the thread with another agent (only before its first message).
    SwitchAgent(AgentKind),
    ContinueWith(AgentKind),
    /// Make the thread's agent the one new threads in its project start with.
    MakeAgentDefault,
    /// Make the thread's model and effort the default for new threads in its project.
    MakeModelDefault,
    /// Make the thread's account the default for new threads in its project.
    MakeAccountDefault,
    /// Make the thread's mode the default for new threads in its project.
    MakeModeDefault,
    /// Sign in to the thread's agent in a terminal (`claude auth login` for its account).
    LogIn,
    /// Open Settings directly on the Accounts tab.
    OpenAccounts,
    /// Open a terminal with this command on its command line, not run (a reply's code block).
    RunInTerminal(String),
    /// Pick another of the project's sessions to show (`/resume`).
    Resume,
    /// Have the agent deal with what comes up on a pull request (`/watch`).
    Watch(crate::watch::Target),
    /// Start a thread in a new worktree, from the warning that another thread changed a file.
    NewWorktree,
    /// Go back to one of the user's messages, or fork from it (`/rewind`), starting at this one.
    Rewind(Option<usize>),
    /// Show what changed while the agent answered this message.
    TurnChanges(usize),
}

/// Side questions kept per thread; the oldest go first.
const SIDE_QUESTIONS_KEPT: usize = 30;

impl EventEmitter<ThreadAction> for ThreadView {}

/// Rich-text style for a user message bubble filled with the app's accent (`theme.primary`).
///
/// `gpui_base::TextView`'s built-in `inherit_text_color` only adapts links, selection, code,
/// quotes and borders when the bubble's ink is inverted in lightness from `theme.foreground`.
/// When the accent's readable ink matches the page's polarity (white text on a dark-theme blue
/// accent, or black text on a light-theme yellow accent), `theme.link` and `theme.selection`
/// are both the accent itself and would vanish on the bubble. Deriving every role from
/// `theme.primary_foreground` keeps all Markdown readable on every accent in light and dark themes.
fn user_bubble_text_style(theme: &gpui_kit::component::Theme) -> gpui_kit::base::TextViewStyle {
    let fg = theme.primary_foreground;
    let code_bg = fg.opacity(0.12);
    let radius = theme.semantic_tokens().radius.md;
    let mut rounded = StyleRefinement::default();
    rounded.corner_radii.top_left = Some(radius.into());
    rounded.corner_radii.top_right = Some(radius.into());
    rounded.corner_radii.bottom_left = Some(radius.into());
    rounded.corner_radii.bottom_right = Some(radius.into());
    let table = rounded.clone().bg(transparent_black());
    let table_head = StyleRefinement::default().bg(code_bg).text_color(fg);
    // `is_dark` describes the surface behind this text: light ink means a dark accent fill.
    let dark_surface = fg.l > 0.5;
    gpui_kit::base::TextViewStyle::default()
        .with_foreground(fg)
        .with_muted_foreground(fg.opacity(0.7))
        .with_link(fg)
        .with_selection(fg.opacity(0.25))
        .with_code_background(code_bg)
        .with_border(fg.opacity(0.2))
        .with_code_block(rounded)
        .with_table(table)
        .with_table_head(table_head)
        .with_table_row_hover(fg.opacity(0.08))
        .with_inline_code(HighlightStyle { background_color: Some(code_bg), ..Default::default() })
        .with_dark(dark_surface)
}

type CodeBlockHighlighter =
    dyn Fn(&gpui_kit::base::text::CodeBlock) -> Vec<(std::ops::Range<usize>, HighlightStyle)> + Send + Sync;

/// A shared no-op syntax highlighter for fenced code blocks inside an accent-filled user bubble,
/// where page-theme syntax colours can clash or vanish. Sharing one `Arc` avoids per-frame reflows.
fn no_code_highlight() -> Arc<CodeBlockHighlighter> {
    static NONE: std::sync::OnceLock<Arc<CodeBlockHighlighter>> = std::sync::OnceLock::new();
    NONE.get_or_init(|| Arc::new(|_| Vec::new())).clone()
}

/// The buttons in the corner of a reply's code block: Copy, and on a shell block, Run in
/// terminal, which opens a terminal with the command typed but not run.
fn code_block_buttons(block: &gpui_kit::base::text::CodeBlock, thread: WeakEntity<ThreadView>) -> AnyElement {
    use gpui_kit::{assets::IconName, component::clipboard::Clipboard};
    let shell = block.lang().is_some_and(|lang| is_shell(lang.as_ref()));
    let code = if shell { command_text(&block.code()) } else { block.code().to_string() };
    h_flex()
        .gap_0p5()
        .when(shell, |el| {
            let command = code.clone();
            el.child(
                Button::new("run")
                    .ghost()
                    .xsmall()
                    .icon(IconName::SquareTerminal)
                    .tooltip("Run in terminal (typed, not run: press Enter there)")
                    .on_click(move |_, _, cx| {
                        let action = ThreadAction::RunInTerminal(command.clone());
                        let _ = thread.update(cx, |_, cx| cx.emit(action));
                    }),
            )
        })
        .child(Clipboard::new("copy").value(code).tooltip("Copy"))
        .into_any_element()
}

/// A code block's language that is a shell's, so its contents are a command to run.
fn is_shell(lang: &str) -> bool {
    matches!(lang.to_ascii_lowercase().as_str(), "bash" | "sh" | "shell" | "zsh" | "fish" | "console" | "shell-session")
}

/// A shell block's command as the user would type it: without a trailing newline, and without
/// the `$ ` prompts some replies put in front of every line.
fn command_text(code: &str) -> String {
    let code = code.trim_end();
    let lines: Vec<&str> = code.lines().filter(|l| !l.trim().is_empty()).collect();
    if !lines.is_empty() && lines.iter().all(|l| l.starts_with("$ ")) {
        return code.lines().map(|l| l.strip_prefix("$ ").unwrap_or(l)).collect::<Vec<_>>().join("\n");
    }
    code.to_string()
}

/// What the composer's menus offer, provided by the workspace.
#[derive(Clone, Default)]
pub struct MenuContext {
    /// The agents a thread can run (Claude, and those installed), and the project's default.
    pub agents: Vec<AgentKind>,
    pub project_agent: AgentKind,
    /// (id, name) of every account.
    pub accounts: Vec<(String, String)>,
    pub project_name: String,
    pub project_account: String,
    pub project_mode: PermissionMode,
    /// The models the thread's account offers, and the project's default model and effort.
    pub models: Vec<crate::agent::ModelChoice>,
    pub project_model: Option<String>,
    pub project_effort: Option<String>,
    /// The project folder for display (`~/Projects/TJ`), and its git branch.
    pub project_dir: String,
    pub branch: Option<String>,
    /// The slash commands `claude` offers in this project on the thread's account.
    pub commands: Vec<crate::agent::SlashCommand>,
}

/// The model menu's width; descriptions wrap inside it.
const MODEL_MENU_WIDTH: f32 = 400.0;

/// The widest the conversation and composer get, so lines stay readable in a wide window.
const MAX_CONVERSATION_WIDTH: f32 = 860.0;
/// The stop button's square.
const STOP_SIZE: f32 = 10.0;
/// Who the thread is and where it keeps its transcript.
#[derive(Clone, Default)]
pub struct ThreadSetup {
    pub handoff_from: Option<AgentKind>,
    pub title: Option<String>,
    /// The user named the thread; the overview keeps its own title to itself.
    pub named: bool,
    pub session_id: Option<String>,
    /// The message in that session to go on from (see [`crate::store::ThreadMeta::resume_at`]).
    pub resume_at: Option<String>,
    pub account_id: String,
    pub account_name: String,
    /// The model (`--model` value) and effort chosen for this thread; defaults when `None`.
    pub model_choice: Option<String>,
    pub effort: Option<String>,
    /// Where to append the transcript; nothing is saved when `None` (demos, tests).
    pub transcript: Option<PathBuf>,
}

/// What a prompt box holds, to carry to another thread.
#[derive(Default)]
pub struct Draft {
    text: String,
    attachments: Vec<Attachment>,
    quotes: Vec<Quote>,
}

impl Draft {
    /// Put a message ahead of what the box holds.
    pub fn put_first(&mut self, text: &str, attachments: Vec<Attachment>) {
        self.text = if self.text.trim().is_empty() { text.to_owned() } else { format!("{text}\n\n{}", self.text) };
        self.attachments.splice(0..0, attachments);
    }
}

/// How the thread starts its agent when the first prompt is sent.
pub enum Backend {
    Claude(SessionOptions),
    /// An agent that speaks ACP (Codex or Antigravity).
    Acp(AcpOptions),
    /// Plays back canned events (demos and tests); the events start on the first prompt.
    Scripted(Vec<(std::time::Duration, AgentEvent)>),
}

impl Backend {
    /// The agent it runs. Scripted threads stand in for Claude.
    pub fn kind(&self) -> AgentKind {
        match self {
            Backend::Acp(options) => options.agent,
            Backend::Claude(_) | Backend::Scripted(_) => AgentKind::Claude,
        }
    }

    fn permission_mode(&self) -> PermissionMode {
        match self {
            Backend::Claude(options) => options.permission_mode,
            Backend::Acp(options) => options.permission_mode,
            Backend::Scripted(_) => PermissionMode::default(),
        }
    }

    /// What the next process starts with.
    fn set_permission_mode(&mut self, mode: PermissionMode) {
        match self {
            Backend::Claude(options) => options.permission_mode = mode,
            Backend::Acp(options) => options.permission_mode = mode,
            Backend::Scripted(_) => {}
        }
    }

    fn set_model(&mut self, model: Option<String>) {
        match self {
            Backend::Claude(options) => options.model = model,
            Backend::Acp(options) => options.model = model,
            Backend::Scripted(_) => {}
        }
    }

    fn set_effort(&mut self, effort: Option<String>) {
        match self {
            Backend::Claude(options) => options.effort = effort,
            Backend::Acp(options) => options.effort = effort,
            Backend::Scripted(_) => {}
        }
    }

    fn cwd(&self) -> Option<PathBuf> {
        match self {
            Backend::Claude(options) => Some(options.cwd.clone()),
            Backend::Acp(options) => Some(options.cwd.clone()),
            Backend::Scripted(_) => None,
        }
    }

    /// Resolve this thread’s helper and workspace. Scripted threads run no helpers.
    fn helper(&self, job: crate::helper::Job, cx: &App) -> Option<(crate::helper::Target, PathBuf)> {
        let (cwd, own) = match self {
            Backend::Claude(options) => (options.cwd.clone(), options.config_dir.clone()),
            Backend::Acp(options) => (options.cwd.clone(), crate::helper::default_dir(cx)),
            Backend::Scripted(_) => return None,
        };
        if !crate::helper::enabled(cx) {
            return None;
        }
        crate::helper::target_if_allowed(job, self.kind(), own, cx).map(|target| (target, cwd))
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    Idle,
    Running,
    AwaitingApproval,
}

#[derive(Clone, Copy, PartialEq)]
enum NoticeKind {
    Info,
    Warning,
    Error,
}

struct ToolRow {
    id: String,
    name: String,
    /// The call's arguments, which the card's body lays out (the command, the edit, ...).
    input: Value,
    /// Pictures the tool returned, shown in the card.
    images: Vec<tool_card::Picture>,
    /// A Bash call's command and output, coloured once.
    shell: Option<tool_card::ShellText>,
    /// The card body's scroll position, and whether it overflows.
    scroll: ScrollHandle,
    summary: String,
    status: ToolStatus,
    output: Option<String>,
    expanded: bool,
    /// When the call began running (after its approval, if it needed one); none when replayed.
    started: Option<std::time::Instant>,
    /// How long the call ran.
    took: Option<std::time::Duration>,
    /// When this call started a subagent: what it's doing and what it did.
    subagent: Option<Subagent>,
    /// When this call left a shell running in the background: where its output goes, and how
    /// it ended.
    background: Option<Background>,
    /// When this call edits a file another open thread has uncommitted edits in.
    shared: Option<SharedFile>,
}

/// The warning on an edit's card that another thread changed the file too.
#[derive(Clone, Debug, PartialEq)]
pub struct SharedFile {
    /// Its name.
    pub file: String,
    /// The other threads, as they read in a sentence.
    pub with: String,
    /// Whether TJ can make a worktree here.
    pub worktree: bool,
}

/// A shell Claude left running in the background (Bash with `run_in_background`, or Monitor).
/// Its call returns at once; Claude Code reports later, as a task, when it ends.
#[derive(Default)]
struct Background {
    /// The file Claude Code writes what it prints to.
    output_file: Option<PathBuf>,
    /// Set when it ends: how, and Claude Code's line about it.
    ended: Option<(activity::State, String)>,
}

/// A tool row as an entry in the activity list, if it's a shell command, a background shell or
/// a subagent.
fn activity_item(tool: &ToolRow) -> Option<activity::Item> {
    let text = |key: &str| tool.input.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let state = |status: ToolStatus| match status {
        ToolStatus::Running => activity::State::Running,
        ToolStatus::Done => activity::State::Done,
        ToolStatus::Failed => activity::State::Failed,
    };
    let command = || text("description").or(text("command")).map(tool_card::first_line).unwrap_or_default();
    let (kind, title, state, note) = match (tool.name.as_str(), &tool.background, &tool.subagent) {
        (_, Some(background), _) => {
            let state = match &background.ended {
                Some((state, _)) => *state,
                // The call that started it failed: it never ran.
                None if tool.status == ToolStatus::Failed => activity::State::Failed,
                None => activity::State::Running,
            };
            (activity::Kind::Background, command(), state, Some("background".to_string()))
        }
        (_, None, _) if tool.shell.is_some() => (
            activity::Kind::Shell,
            text("description").map(tool_card::first_line).unwrap_or_else(|| tool.summary.clone()),
            state(tool.status),
            tool.took.map(activity::took),
        ),
        ("Agent" | "Task", _, sub) => {
            let sub = sub.as_ref();
            let agent_type = sub.and_then(|s| s.agent_type.clone()).or(text("subagent_type").map(str::to_owned));
            let tools = sub.and_then(|s| s.tool_uses).map(|n| format!("{n} tool{}", if n == 1 { "" } else { "s" }));
            let note = [agent_type, tools].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            (activity::Kind::Subagent, tool.summary.clone(), state(tool.status), Some(note).filter(|n| !n.is_empty()))
        }
        _ => return None,
    };
    Some(activity::Item { id: tool.id.clone(), kind, title, state, note })
}

/// Whether a call leaves a shell running after it returns.
fn is_background(name: &str, input: &Value) -> bool {
    name == "Monitor" || input.get("run_in_background").and_then(Value::as_bool) == Some(true)
}

/// The output file named in a background call's result ("Output is being written to: <path>.").
fn background_output_file(output: &str) -> Option<PathBuf> {
    let rest = output.split_once("Output is being written to: ")?.1;
    let path = rest.split_whitespace().next()?.trim_end_matches('.');
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// A subagent's work, shown inside the Agent tool row that started it.
#[derive(Default)]
struct Subagent {
    agent_type: Option<String>,
    /// What it's doing right now, while it runs.
    now: Option<String>,
    /// Its tool calls and messages, in order.
    log: Vec<String>,
    tool_uses: Option<u64>,
    tokens: Option<u64>,
    /// Set when it finishes: its status ("completed", "failed", ...) and report.
    finished: Option<String>,
    summary: Option<String>,
}

/// How many log lines a subagent keeps.
const SUBAGENT_LOG_LINES: usize = 60;

struct ApprovalRow {
    request: PermissionRequest,
    kind: ApprovalKind,
    /// `None` while waiting; otherwise what happened, shown in place of the buttons.
    outcome: Option<String>,
    /// Created on first render, since an input needs a window.
    feedback: Option<Entity<InputState>>,
}

/// What the agent is waiting on: an ordinary tool call, a question for the user, a plan, or
/// an MCP server's request for input.
enum ApprovalKind {
    Tool,
    /// Boxed: a question card is much larger than the other transcript rows.
    Question(Box<QuestionCard>),
    Plan(Entity<TextViewState>),
    Elicitation(Box<ElicitationCard>),
}

// An approval row is several times larger than the others, but a transcript holds hundreds
// of rows at most, and boxing it would complicate every match on the cards.
#[allow(clippy::large_enum_variant)]
enum Row {
    /// What the user sent (shown, and as typed), and the images that went with it.
    User(Entity<TextViewState>, SharedString, Vec<Arc<gpui_kit::Image>>),
    Assistant(AssistantRow),
    Tool(ToolRow),
    Approval(ApprovalRow),
    Notice(NoticeKind, SharedString),
    Footer(SharedString),
}

/// A block of Claude's text. An 80/20 summary at its end is drawn as a card, not as text.
struct AssistantRow {
    /// The text above the summary (all of it when there is none).
    body: Entity<TextViewState>,
    /// Everything that arrived, summary included.
    raw: String,
    /// Where the summary starts in `raw`, and its card.
    summary: Option<(usize, SummaryCard)>,
    /// The project folder, which Markdown files named in the text are relative to.
    root: PathBuf,
    /// What `body` shows: the text above the summary, with Markdown files it names made links.
    linked: String,
    /// Whether each path the text named is a file. No tool runs while one block of text
    /// streams in, so the answer holds for the whole block.
    exists: HashMap<String, bool>,
}

impl AssistantRow {
    fn new(text: &str, root: PathBuf, cx: &mut App) -> Self {
        let body = cx.new(|cx| TextViewState::markdown("", cx).selectable(true));
        let mut row =
            Self { body, raw: String::new(), summary: None, root, linked: String::new(), exists: HashMap::new() };
        row.push_str(text, cx);
        row
    }

    /// Add streamed text. Returns whether an 80/20 summary card was just made.
    fn push_str(&mut self, text: &str, cx: &mut App) -> bool {
        self.raw.push_str(text);
        let at = summary::split(&self.raw);
        let shown = match at {
            Some(at) => self.raw[..at].trim_end(),
            None => &self.raw,
        };
        let (root, exists) = (&self.root, &mut self.exists);
        self.linked = md_link::linkify(shown, |path| {
            *exists.entry(path.to_string()).or_insert_with(|| md_link::resolve(root, path).is_file())
        });
        // Text that only grew is appended, so it streams; a mention that just became a link
        // replaces the text.
        self.body.update(cx, |b, cx| b.set_text(&self.linked, cx));
        let Some(at) = at else {
            self.summary = None;
            return false;
        };
        let made = self.summary.is_none();
        let (was, card) = self.summary.get_or_insert_with(|| (at, SummaryCard::new()));
        *was = at;
        card.sync(summary::parse(&self.raw[at..]), cx);
        made
    }
}

/// An image waiting in the prompt box for the next message.
pub struct Attachment {
    image: crate::agent::PromptImage,
    preview: Arc<gpui_kit::Image>,
}

/// A message sent while the agent was busy. It waits under the conversation until the agent
/// takes it in, and joins the conversation there, so the transcript shows what the agent read
/// in the order it read it.
struct Waiting {
    /// What the agent reports it by.
    id: String,
    text: String,
    attachments: Vec<Attachment>,
    /// The agent has it (Claude Code queues it itself); otherwise the thread sends it when the
    /// turn ends.
    handed: bool,
    /// Send now was pressed.
    sending_now: bool,
    /// Edit or Stop asked the agent to give it back.
    withdrawing: bool,
}

/// Something added to the prompt box for the next message to carry: a tool call to ask
/// about, or comments from the review.
struct Quote {
    /// The tool call's, so it's added once.
    tool_id: Option<String>,
    /// The chip: the tool's icon, its name and its one-line summary.
    icon: gpui_kit::assets::IconName,
    label: String,
    /// What the message carries (`tool_card::quote`).
    text: String,
}

/// The `@file` picker, open while a mention is being typed.
struct MentionPicker {
    matches: Vec<String>,
    selected: usize,
}

/// The `/command` picker, open while the prompt's first word is a slash and a name.
struct CommandPicker {
    matches: Vec<crate::agent::SlashCommand>,
    selected: usize,
    /// What's typed after the slash.
    query: String,
}

/// How many commands the picker shows at once (it scrolls through the rest).
const COMMANDS_SHOWN: usize = 50;

/// Where the message navigator goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageStep {
    First,
    Previous,
    Next,
    Last,
}

/// Where the reader is among the user's messages (each counted from 0). The GitHub tab uses it
/// for a pull request's comments too.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MessageNav {
    pub count: usize,
    /// The message being read: the one picked, else the last one at or above the top of the
    /// transcript. `None` above the first.
    pub current: Option<usize>,
    pub previous: Option<usize>,
    pub next: Option<usize>,
}

impl MessageNav {
    /// `rows` are the rows the messages are in, in order; `top` is the top of the transcript.
    pub fn new(rows: &[usize], top: ListOffset, pinned: Option<usize>) -> Self {
        let count = rows.len();
        if let Some(n) = pinned.filter(|n| *n < count) {
            return Self {
                count,
                current: Some(n),
                previous: n.checked_sub(1),
                next: Some(n + 1).filter(|n| *n < count),
            };
        }
        // After a jump to the end the top is the row count until the list lays out again,
        // which still puts every message above it.
        let current = rows.iter().rposition(|&ix| ix <= top.item_ix);
        // Partway into a message's reply, Previous goes back to its start first.
        let previous = match current {
            Some(n) if rows[n] < top.item_ix || top.offset_in_item > px(0.) => Some(n),
            Some(n) => n.checked_sub(1),
            None => None,
        };
        let next = current.map_or(0, |n| n + 1);
        Self { count, current, previous, next: (next < count).then_some(next) }
    }
}

pub struct ThreadView {
    pub(crate) workspace: Option<(gpui_kit::WeakEntity<crate::workspace::Workspace>, String)>,
    pub title: Option<String>,
    /// The user named the thread, so the overview's title doesn't replace it.
    pub named: bool,
    pub account_id: String,
    pub account_name: String,
    rows: Vec<Row>,
    /// The conversation as plain text ("User: ..." / "Claude: ..."), for account handoffs.
    plain: Vec<String>,
    plain_current: Option<usize>,
    /// The user pressed Stop during this turn, so its end isn't announced.
    interrupted: bool,
    log: Option<TranscriptWriter>,
    /// Streamed text not yet written to the transcript; saved as one delta per block.
    pending_text: String,
    replaying: bool,
    /// A queued prompt or session ID alone does not establish delivery.
    pub(crate) handoff_from: Option<AgentKind>,
    /// Context to prepend after an account or agent switch.
    handoff: Option<String>,
    /// While the handoff summary is being written: the accounts it's between. Bumped
    /// `handoff_run` makes an older summary that arrives late be ignored.
    summarizing: Option<(String, String)>,
    handoff_run: u64,
    /// A message sent while the summary was still being written; it goes out when it's ready.
    queued: Option<(String, Vec<crate::agent::PromptImage>)>,
    /// Messages sent while the agent was busy, oldest first, until it takes them in.
    waiting: Vec<Waiting>,
    /// Waiting messages given back, for the prompt box at the next frame (setting its text
    /// needs the window).
    given_back: Vec<String>,
    /// Send now stopped the turn under way to make room: its end is no failure to report.
    making_way: bool,
    /// Set by replay when the last account switch was never followed by a message.
    unsent_switch: Option<(String, String)>,
    /// Files the agent wrote or edited in this thread (paths as the tools gave them).
    pub touched: HashSet<String>,
    /// The tool card the keyboard is on, by its call.
    picked_card: Option<String>,
    /// The buttons of the menus under the prompt box: account, mode and model.
    menu_buttons: [FocusHandle; 3],
    /// Goal, Now, Next and tasks, kept by a cheap model.
    pub overview: Overview,
    /// The agent's `overview_update` calls, kept out of the transcript and the helper's input.
    overview_calls: HashSet<String>,
    /// The agent has written the overview since the latest request.
    overview_by_agent: bool,
    /// Counts overview changes, so a helper answer that the agent has since overtaken is dropped.
    overview_version: u64,
    /// How much of `plain` the overview has read.
    overview_mark: usize,
    /// How much of `plain` the overview must cover to describe the latest request.
    latest_prompt_mark: usize,
    pub overview_busy: bool,
    overview_again: bool,
    /// Tokens in the latest request, and the model's context window.
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// What the account and mode menus offer.
    pub menus: MenuContext,
    /// The model and effort picked for this thread (`None`: Claude Code's defaults).
    pub model_choice: Option<String>,
    pub effort: Option<String>,
    scroller: Entity<MessageScrollerState>,
    transcript_view: Entity<TranscriptView>,
    /// The user's message (counted from 0) that First, Previous, Next or Last message went to;
    /// kept until the transcript is scrolled by hand, as the last ones can't reach the top.
    message_pin: Option<usize>,
    /// The pull request the thread watches: its number, and how it stands.
    pub watching: Option<(SharedString, SharedString)>,
    /// Where the transcript was painted, so a scroll or click in it ends `message_pin`.
    transcript_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// A 3 or 4 word label for each of the user's messages (counted from 0) that has one.
    labels: HashMap<usize, String>,
    /// Labels are being written; `label_again` asks for another batch when they're in.
    labeling: bool,
    label_again: bool,
    /// The find bar, while it's open.
    find: Option<find::Find>,
    pub(crate) council: Option<Entity<crate::workspace::council_view::Council>>,
    prompt: Entity<TextareaState>,
    /// Where attached images are saved, next to the transcript (none for demos and tests).
    files_dir: Option<PathBuf>,
    /// Images that go with the next message.
    attachments: Vec<Attachment>,
    /// Tool calls the next message asks about.
    quotes: Vec<Quote>,
    /// What `/btw` asked and was told, while TJ runs.
    side_questions: Vec<SideQuestion>,
    mention: Option<MentionPicker>,
    command_picker: Option<CommandPicker>,
    /// The messages sent here, for Up and Down in the prompt box.
    history: crate::composer::PromptHistory,
    command_scroll: ScrollHandle,
    /// The slash commands the running session said it accepts; until it has, the workspace's list.
    session_commands: Vec<crate::agent::SlashCommand>,
    /// The project's files, for the picker; listed again each time a mention starts.
    project_files: Option<Arc<Vec<String>>>,
    listing_files: bool,
    backend: Option<Backend>,
    /// The agent the backend runs.
    pub agent_kind: AgentKind,
    /// The models the running session listed (agents that list them only once a session
    /// starts); the workspace keeps them for the agent's other threads.
    pub listed_models: Option<Vec<crate::agent::ModelChoice>>,
    /// The permission modes the running session listed, in its agent's words.
    listed_modes: Option<Vec<crate::agent::ModeChoice>>,
    agent: Option<Box<dyn AgentSession>>,
    _pump: Option<Task<()>>,
    /// Background work the running process started (shells, subagents, monitors). Stopping
    /// the process would end it, so a process with any is never stopped for being idle.
    background: HashSet<String>,
    /// When the process last did something or was sent something.
    last_active: std::time::Instant,
    /// The "newer than tested" warning was shown; a resumed process doesn't repeat it.
    version_warned: bool,
    /// The assistant text row that deltas go to.
    current_text: Option<usize>,
    pub status: Status,
    pub mode: PermissionMode,
    pub session_id: Option<String>,
    /// The message in that session to go on from (see [`crate::store::ThreadMeta::resume_at`]).
    pub(crate) resume_at: Option<String>,
    /// Files are going back to an earlier message: nothing is sent meanwhile.
    pub(crate) held: bool,
    /// The turn under way, by the name of its file snapshots.
    turn: Option<String>,
    /// The agent's latest message in its session, by its id there.
    last_message: Option<String>,
    pub model: Option<String>,
    /// What the finished turns cost.
    pub cost_usd: f64,
    /// What the turn under way has cost so far, priced from its tokens; its own cost replaces
    /// this when it finishes.
    pub cost_estimate: f64,
    /// While replaying an old transcript: Claude Code's running total at the last turn, to work
    /// each turn's cost out from.
    legacy_total: f64,
    /// What a scripted agent was asked to do; tests read it.
    pub scripted_log: Option<Arc<Mutex<Vec<ScriptedCall>>>>,
}

impl ThreadView {
    #[cfg(test)]
    pub fn new(backend: Backend, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::open(ThreadSetup::default(), backend, window, cx)
    }

    /// A thread with an identity, replaying its saved transcript if there is one.
    pub fn open(setup: ThreadSetup, backend: Backend, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mode = backend.permission_mode();
        let agent_kind = backend.kind();
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 8)
                .submit_on_enter(true)
                .placeholder("Ask anything…  (Enter sends, Shift+Enter adds a line)")
        });
        cx.subscribe_in(&prompt, window, |this, _, event: &InputEvent, window, cx| match event {
            // Shift+Enter has already inserted a newline; only a plain or Ctrl+Enter sends.
            InputEvent::PressEnter { shift: false, .. } => this.submit(window, cx),
            InputEvent::Change => {
                // Typing over a recalled message makes it the draft. (Recalling doesn't
                // count: setting the value is not a change.)
                this.history.stop();
                this.leave_card(cx);
                this.update_mention(cx);
                this.update_command_picker(cx);
            }
            _ => {}
        })
        .detach();

        cx.observe_global::<crate::accounts::AccountGuard>(|_, cx| cx.notify()).detach();

        let records = setup.transcript.as_deref().map(crate::store::read_transcript).unwrap_or_default();
        let log = setup.transcript.as_deref().and_then(|path| TranscriptWriter::open(path).ok());
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let thread = cx.entity();
        let transcript_view = cx.new(|cx| {
            cx.observe(&thread, |_, _, cx| cx.notify()).detach();
            cx.observe(&scroller, |_, _, cx| cx.notify()).detach();
            TranscriptView(thread.downgrade())
        });
        let mut this = Self {
            title: setup.title,
            named: setup.named,
            account_id: setup.account_id,
            account_name: setup.account_name,
            rows: Vec::new(),
            plain: Vec::new(),
            plain_current: None,
            interrupted: false,
            log: None,
            pending_text: String::new(),
            replaying: false,
            handoff_from: setup.handoff_from,
            handoff: None,
            summarizing: None,
            handoff_run: 0,
            queued: None,
            waiting: Vec::new(),
            given_back: Vec::new(),
            making_way: false,
            unsent_switch: None,
            touched: HashSet::new(),
            picked_card: None,
            menu_buttons: std::array::from_fn(|_| cx.focus_handle()),
            workspace: None,
            overview_calls: HashSet::new(),
            overview_by_agent: false,
            overview_version: 0,
            overview: Overview::default(),
            overview_mark: 0,
            latest_prompt_mark: 0,
            overview_busy: false,
            overview_again: false,
            context_tokens: None,
            context_window: None,
            menus: MenuContext::default(),
            model_choice: setup.model_choice.clone(),
            effort: setup.effort.clone(),
            scroller,
            transcript_view,
            message_pin: None,
            watching: None,
            transcript_bounds: Rc::new(Cell::new(Bounds::default())),
            labels: HashMap::new(),
            labeling: false,
            label_again: false,
            find: None,
            council: None,
            prompt,
            files_dir: setup.transcript.as_deref().map(crate::composer::files_dir),
            attachments: Vec::new(),
            quotes: Vec::new(),
            side_questions: Vec::new(),
            mention: None,
            command_picker: None,
            history: Default::default(),
            command_scroll: ScrollHandle::new(),
            session_commands: Vec::new(),
            project_files: None,
            listing_files: false,
            backend: Some(backend),
            agent_kind,
            listed_models: None,
            listed_modes: None,
            agent: None,
            _pump: None,
            background: HashSet::new(),
            last_active: std::time::Instant::now(),
            version_warned: false,
            current_text: None,
            status: Status::Idle,
            mode,
            session_id: None,
            resume_at: None,
            turn: None,
            last_message: None,
            held: false,
            model: None,
            cost_usd: 0.0,
            cost_estimate: 0.0,
            legacy_total: 0.0,
            scripted_log: None,
        };
        let recorded_source = records
            .iter()
            .rev()
            .find_map(|r| match r {
                Record::AgentSwitch { from, to } => Some((*to == agent_kind).then_some(*from)),
                Record::AccountSwitch { .. } => Some(None),
                Record::Rewound { told, .. } => Some(told.then_some(agent_kind)),
                _ => None,
            })
            .flatten();
        this.replay(records, cx);
        this.log = log;
        if let Some(from) = setup.handoff_from
            && recorded_source != Some(from)
        {
            this.write(Record::AgentSwitch { from, to: agent_kind });
            this.agent_boundary(from, agent_kind, cx);
        }
        // Older transfers and account-filtered sessions can lack a resumable ID.
        if setup.session_id.is_none() && this.handoff_from.is_none() {
            this.handoff_from = recorded_source;
        }
        if this.handoff_from.is_some() {
            this.handoff = Some(crate::handoff::agent_context(
                &this.plain,
                &this.overview,
                &this.touched,
                setup.transcript.as_deref(),
            ));
        }
        // The saved session id wins over one seen in the transcript (an account switch clears it).
        this.session_id = setup.session_id;
        this.resume_at = setup.resume_at.filter(|_| this.session_id.is_some());
        // Messages sent before labels existed get theirs once.
        this.label_messages(cx);
        // Switched accounts but never sent a message: prepare that handoff again.
        if let Some((from, to)) = this.unsent_switch.take()
            && this.session_id.is_none()
        {
            this.start_handoff(&from, &to, cx);
        }
        this
    }

    /// Rebuild the transcript from saved records, without writing them again.
    fn replay(&mut self, records: Vec<Record>, cx: &mut Context<Self>) {
        self.replaying = true;
        for record in records {
            match record {
                Record::Prompt { text, images } => {
                    self.unsent_switch = None;
                    let previews = images.iter().filter_map(|name| self.load_saved_image(name)).collect();
                    self.push_prompt_row(&text, previews, cx)
                }
                Record::Event { event } => self.handle(event, cx),
                Record::Decision { request_id, outcome } => {
                    if let Some(Row::Approval(row)) =
                        self.rows.iter_mut().find(|r| matches!(r, Row::Approval(a) if a.request.id == request_id))
                    {
                        row.outcome = Some(outcome);
                    }
                }
                Record::AgentSwitch { from, to } => self.agent_boundary(from, to, cx),
                Record::AccountSwitch { from, to } => {
                    self.notice(NoticeKind::Info, format!("Switched from {from} to {to}."), cx);
                    self.unsent_switch = Some((from, to));
                }
                Record::Overview { overview, mark } => {
                    self.overview = overview;
                    self.overview_mark = mark.min(self.plain.len());
                }
                Record::Label { message, label } => {
                    self.labels.insert(message, label);
                }
                Record::SummaryTime { at } => self.stamp_summary(at),
                Record::TurnStart { .. } => {}
                // A turn without a message of its own ends where the one before it did.
                Record::TurnEnd { point } => self.last_message = point.and_then(|p| p.message),
                Record::Rewound { cost_usd, note, .. } => {
                    self.cost_usd = cost_usd;
                    self.cost_estimate = 0.0;
                    self.context_tokens = None;
                    self.unsent_switch = None;
                    self.notice(NoticeKind::Info, note, cx);
                }
            }
        }
        // Whatever was waiting or running belonged to a process that is gone.
        self.end_orphaned_shells();
        self.retire_approvals();
        self.current_text = None;
        self.plain_current = None;
        self.status = Status::Idle;
        // A turn that never finished was still spent.
        self.cost_usd += std::mem::take(&mut self.cost_estimate);
        self.replaying = false;
    }

    fn retire_approvals(&mut self) {
        for row in &mut self.rows {
            if let Row::Approval(row) = row
                && row.outcome.is_none()
            {
                row.outcome = Some("No longer needed".into());
            }
        }
    }

    /// What the thread has cost, the turn under way included.
    pub fn cost(&self) -> f64 {
        self.cost_usd + self.cost_estimate
    }

    fn write(&mut self, record: Record) {
        if self.replaying {
            return;
        }
        if let Some(log) = &mut self.log {
            if !self.pending_text.is_empty() {
                let text = std::mem::take(&mut self.pending_text);
                let _ = log.append(&Record::Event { event: AgentEvent::TextDelta(text) });
            }
            let _ = log.append(&record);
        }
    }

    fn can_transfer(&self) -> bool {
        !self.plain.is_empty()
            && self.status == Status::Idle
            && self.background.is_empty()
            && self.waiting.is_empty()
            && self.queued.is_none()
            && !self.has_pending_approval()
    }

    pub fn check_transfer(&mut self, to: AgentKind, cx: &mut Context<Self>) -> bool {
        if to == self.agent_kind || !self.can_transfer() {
            return false;
        }
        if let Some(reason) = crate::accounts::sync_blocked_reason(cx, to) {
            self.notice(NoticeKind::Error, reason, cx);
            cx.notify();
            return false;
        }
        true
    }

    // Replay must discard the old provider's session capabilities too.
    fn agent_boundary(&mut self, from: AgentKind, to: AgentKind, cx: &mut Context<Self>) {
        self.unsent_switch = None;
        self.session_id = None;
        self.resume_at = None;
        self.last_message = None;
        self.model = None;
        self.listed_models = None;
        self.listed_modes = None;
        self.session_commands.clear();
        self.context_tokens = None;
        self.context_window = None;
        self.current_text = None;
        self.plain_current = None;
        self.version_warned = false;
        self.legacy_total = 0.;
        self.overview_calls.clear();
        self.interrupted = false;
        self.making_way = false;
        let text = if from == to {
            format!(
                "The agent's earlier session can't go on here. Your next message starts a new {} session, with this conversation as context.",
                to.label()
            )
        } else {
            format!("Handed off from {} to {}.", from.label(), to.label())
        };
        self.notice(NoticeKind::Info, text, cx);
    }

    pub fn continue_with(&mut self, to: AgentKind, setup: ThreadSetup, backend: Backend, cx: &mut Context<Self>) {
        let from = self.agent_kind;
        self.handoff_from = Some(from);
        self._pump = None;
        self.agent = None;
        self.handoff_run += 1;
        self.summarizing = None;
        self.write(Record::AgentSwitch { from, to });
        self.agent_boundary(from, to, cx);
        self.agent_kind = to;
        self.backend = Some(backend);
        self.account_id = setup.account_id;
        self.account_name = setup.account_name;
        self.model_choice = setup.model_choice;
        self.effort = setup.effort;
        self.command_picker = None;
        self.handoff = Some(crate::handoff::agent_context(
            &self.plain,
            &self.overview,
            &self.touched,
            setup.transcript.as_deref(),
        ));
        self.send(crate::handoff::CONTINUE, cx);
    }

    /// Move the thread to another account. The next message starts a new Claude session there,
    /// given this conversation's transcript as context, since a session can't change accounts.
    pub fn set_account(&mut self, id: &str, name: &str, config_dir: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.account_id == id {
            return;
        }
        self.cut_turn_short(cx);
        let from = std::mem::replace(&mut self.account_name, name.to_string());
        self.handoff_from = None;
        self.account_id = id.to_string();
        if let Some(Backend::Claude(options)) = &mut self.backend {
            options.config_dir = config_dir;
        }
        if !self.plain.is_empty() {
            self.agent = None;
            self._pump = None;
            self.session_id = None;
            self.resume_at = None;
            self.last_message = None;
            self.status = Status::Idle;
            self.write(Record::AccountSwitch { from: from.clone(), to: name.to_string() });
            let summarizing = self.start_handoff(&from, name, cx);
            let context = if summarizing { "a summary of this conversation" } else { "this conversation so far" };
            self.notice(
                NoticeKind::Info,
                format!("Switched from {from} to {name}. Your next message starts a new Claude session on {name}, with {context} as context."),
                cx,
            );
        }
        cx.emit(ThreadChanged);
        cx.notify();
    }

    /// Prepare what the new session is told about the conversation so far. Short ones go word
    /// for word at once; longer ones are summarized in the background, on the new account
    /// (true). Scripted threads (demos, tests) always go word for word.
    fn start_handoff(&mut self, from: &str, to: &str, cx: &mut Context<Self>) -> bool {
        self.handoff_run += 1;
        let helper = match &self.backend {
            Some(backend @ Backend::Claude(_)) if crate::handoff::needs_summary(&self.plain) => {
                backend.helper(crate::helper::Job::Handoff, cx)
            }
            _ => None,
        };
        let (target, cwd) = match helper {
            Some(helper) => helper,
            None => {
                self.summarizing = None;
                self.handoff = Some(crate::handoff::verbatim(from, to, &self.plain));
                return false;
            }
        };
        self.handoff = None;
        self.summarizing = Some((from.to_string(), to.to_string()));
        let (older, _) = crate::handoff::split_recent(&self.plain);
        let (older, overview, run) = (older.to_vec(), self.overview.clone(), self.handoff_run);
        cx.spawn(async move |this, cx| {
            let summary = cx
                .background_executor()
                .spawn(async move { crate::handoff::summarize(&target, &cwd, &overview, &older) })
                .await;
            let _ = this.update(cx, |t: &mut ThreadView, cx| t.finish_handoff(run, summary, cx));
        })
        .detach();
        true
    }

    /// The summary is in (or failed: then the conversation goes word for word). A message
    /// that was waiting for it goes out now.
    fn finish_handoff(&mut self, run: u64, summary: anyhow::Result<String>, cx: &mut Context<Self>) {
        if run != self.handoff_run {
            return;
        }
        let Some((from, to)) = self.summarizing.take() else { return };
        self.handoff = Some(match summary {
            Ok(summary) => {
                let (_, recent) = crate::handoff::split_recent(&self.plain);
                // The waiting message is already in `plain`; it goes after the context, not in it.
                let recent = match &self.queued {
                    Some(_) => &recent[..recent.len().saturating_sub(1)],
                    None => recent,
                };
                crate::handoff::with_summary(&from, &to, &summary, &self.overview, recent)
            }
            Err(err) => {
                eprintln!("tj: handoff summary failed, sending the conversation instead: {err:#}");
                let plain = match &self.queued {
                    Some(_) => &self.plain[..self.plain.len().saturating_sub(1)],
                    None => &self.plain[..],
                };
                crate::handoff::verbatim(&from, &to, plain)
            }
        });
        if let Some((text, images)) = self.queued.take() {
            self.dispatch(&text, images, cx);
        }
        cx.notify();
    }

    /// Give the thread the user's own title; an empty one hands naming back to the overview
    /// (and to the first message, until the overview has one).
    pub fn rename(&mut self, title: &str, cx: &mut Context<Self>) {
        let title = title.trim();
        self.named = !title.is_empty();
        self.title = if self.named {
            Some(title.to_string())
        } else {
            self.overview
                .title
                .clone()
                .or_else(|| self.plain.first().and_then(|m| m.strip_prefix("User: ")).map(title_from))
        };
        cx.emit(ThreadChanged);
        cx.notify();
    }

    /// The user's last `n` messages in this thread, oldest first (context for change summaries).
    pub fn recent_requests(&self, n: usize) -> Vec<String> {
        let mut requests: Vec<String> =
            self.plain.iter().rev().filter_map(|line| line.strip_prefix("User: ")).take(n).map(str::to_owned).collect();
        requests.reverse();
        requests
    }

    /// Pick the model; a running session switches at once, a new one starts with it.
    pub fn set_model_choice(&mut self, model: Option<String>, cx: &mut Context<Self>) {
        if self.model_choice == model {
            return;
        }
        self.model_choice = model.clone();
        if let Some(backend) = &mut self.backend {
            backend.set_model(model.clone());
        }
        // The new model may not offer the current effort level; drop it if so.
        let efforts = self.model_info().map(|m| m.efforts.clone()).unwrap_or_default();
        if self.effort.as_ref().is_some_and(|e| !efforts.contains(e)) {
            self.set_effort(None, cx);
        }
        if let Some(agent) = &self.agent
            && let Err(err) = agent.set_model(model.as_deref())
        {
            self.notice(NoticeKind::Error, format!("Could not switch model: {err:#}"), cx);
        }
        cx.emit(ThreadChanged);
        cx.notify();
    }

    pub fn set_effort(&mut self, effort: Option<String>, cx: &mut Context<Self>) {
        if self.effort == effort {
            return;
        }
        self.effort = effort.clone();
        if let Some(backend) = &mut self.backend {
            backend.set_effort(effort.clone());
        }
        if let Some(agent) = &self.agent
            && let Err(err) = agent.set_effort(effort.as_deref())
        {
            self.notice(NoticeKind::Error, format!("Could not change effort: {err:#}"), cx);
        }
        cx.emit(ThreadChanged);
        cx.notify();
    }

    /// The catalog entry for the picked model (or for "default").
    fn model_info(&self) -> Option<&crate::agent::ModelChoice> {
        let value = self.model_choice.as_deref().unwrap_or("default");
        self.menus.models.iter().find(|m| m.value == value)
    }

    /// "Opus 5.5 · High": the model a session runs, else the one the picked entry resolves
    /// to (also for "default"), else the entry's name; then the effort, when one is set.
    /// Descriptions are never used: accounts word them differently (some add pricing).
    pub fn model_label(&self) -> String {
        let name = self.model_name().unwrap_or_else(|| "Default model".into());
        match &self.effort {
            Some(effort) => format!("{name} · {}", capitalize(effort)),
            None => name,
        }
    }

    /// The model's short name ("Opus 5.5"): the one a session runs, else the one the picked
    /// entry resolves to, else the entry's name.
    pub fn model_name(&self) -> Option<String> {
        let info = self.model_info();
        let resolved = info.and_then(|m| m.resolved.as_deref()).map(short_model);
        match &self.model_choice {
            // A session reports the model that really answered; after a switch it catches up.
            None => self.model.as_deref().map(short_model).or(resolved),
            Some(value) => resolved.or_else(|| info.map(|m| m.name.clone())).or_else(|| Some(value.clone())),
        }
    }

    /// The modes the mode menu offers, in the agent's words.
    pub fn modes(&self) -> Vec<crate::agent::ModeChoice> {
        self.listed_modes.clone().unwrap_or_else(|| crate::agent::ModeChoice::defaults(self.agent_kind))
    }

    /// How the agent names and explains `mode` (TJ's own name when it doesn't list it).
    pub fn mode_choice(&self, mode: PermissionMode) -> crate::agent::ModeChoice {
        self.modes().into_iter().find(|m| m.mode == mode).unwrap_or_else(|| crate::agent::ModeChoice {
            mode,
            name: mode.label().into(),
            description: String::new(),
        })
    }

    /// Where the thread's usage limits are kept: its Claude account's, or its agent's (other
    /// agents have one sign-in for every thread).
    pub fn usage_key(&self) -> String {
        match self.agent_kind {
            AgentKind::Claude => self.account_id.clone(),
            other => format!("agent:{}", other.label().to_lowercase()),
        }
    }

    /// A thread that hasn't started yet shows the intro instead of an empty conversation.
    pub fn is_fresh(&self) -> bool {
        self.rows.is_empty()
    }

    #[cfg(test)]
    pub fn has_pending_handoff(&self) -> bool {
        self.handoff.is_some()
    }

    pub fn prompt_focus(&self, cx: &App) -> FocusHandle {
        if let Some(view) = &self.council {
            return view.read(cx).preferred_focus(cx);
        }
        self.question_focus().unwrap_or_else(|| self.prompt.focus_handle(cx))
    }

    /// Put `text` in the prompt box, ready to edit and send.
    pub fn set_prompt(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt.update(cx, |p, cx| p.set_value(text, window, cx));
        cx.notify();
    }

    pub fn take_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Draft {
        let text = self.prompt_text(cx);
        self.set_prompt("", window, cx);
        Draft { text, attachments: std::mem::take(&mut self.attachments), quotes: std::mem::take(&mut self.quotes) }
    }

    pub fn put_draft(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        self.attachments = draft.attachments;
        self.quotes = draft.quotes;
        self.set_prompt(&draft.text, window, cx);
    }

    pub fn prompt_text(&self, cx: &App) -> String {
        self.prompt.read(cx).value().to_string()
    }

    /// Scroll to the user's `n`th message (1 is the first). False if there isn't one.
    pub fn reveal_prompt(&mut self, n: usize, cx: &mut Context<Self>) -> bool {
        self.go_to_message(n.saturating_sub(1), cx)
    }

    /// What the user sent, first to last.
    fn message_texts(&self) -> Vec<SharedString> {
        self.rows
            .iter()
            .filter_map(|r| match r {
                Row::User(_, text, _) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Ask the helper model to label the user's messages that have no label, newest first, a
    /// batch at a time. At most one call runs at a time.
    fn label_messages(&mut self, cx: &mut Context<Self>) {
        if self.replaying {
            return;
        }
        if self.labeling {
            self.label_again = true;
            return;
        }
        let missing: Vec<(usize, String)> = self
            .message_texts()
            .iter()
            .enumerate()
            .filter(|(n, _)| !self.labels.contains_key(n))
            .map(|(n, text)| (n, text.to_string()))
            .rev()
            .collect();
        if missing.is_empty() {
            return;
        }
        let Some((target, cwd)) = self.backend.as_ref().and_then(|b| b.helper(crate::helper::Job::Labels, cx)) else {
            return;
        };
        let more = missing.len() > crate::labels::BATCH;
        let asked: Vec<(usize, String)> = missing.into_iter().take(crate::labels::BATCH).collect();
        self.labeling = true;
        cx.spawn(async move |this, cx| {
            let result =
                cx.background_executor().spawn(async move { crate::labels::write(&target, &cwd, &asked) }).await;
            let _ = this.update(cx, |t: &mut ThreadView, cx| {
                t.labeling = false;
                let again = std::mem::take(&mut t.label_again);
                match result {
                    Ok(labels) => {
                        let got_any = !labels.is_empty();
                        for (message, label) in labels {
                            t.write(Record::Label { message, label: label.clone() });
                            t.labels.insert(message, label);
                        }
                        cx.notify();
                        // A message the model skipped waits for the next one sent, so a
                        // stubborn one can't keep asking.
                        if got_any && (again || more) {
                            t.label_messages(cx);
                        }
                    }
                    // Not worth a notice: the navigator shows the message's start instead.
                    Err(err) => eprintln!("tj: labelling messages failed: {err:#}"),
                }
            });
        })
        .detach();
    }

    /// The rows the user's messages are in, first to last.
    fn message_rows(&self) -> Vec<usize> {
        self.rows.iter().enumerate().filter(|(_, r)| matches!(r, Row::User(..))).map(|(ix, _)| ix).collect()
    }

    /// Which of the user's messages is in row `ix`.
    fn message_number(&self, ix: usize) -> usize {
        self.rows[..ix].iter().filter(|r| matches!(r, Row::User(..))).count()
    }

    /// Which of the user's messages is being read, and where Previous and Next go.
    fn message_nav(&self, cx: &App) -> MessageNav {
        MessageNav::new(&self.message_rows(), self.scroller.read(cx).logical_scroll_top(), self.message_pin)
    }

    /// Scroll to the user's message `n` (0 is the first) and keep it as the one being read.
    /// False if there isn't one.
    fn go_to_message(&mut self, n: usize, cx: &mut Context<Self>) -> bool {
        let Some(&ix) = self.message_rows().get(n) else { return false };
        self.message_pin = Some(n);
        cx.notify();
        self.scroller.update(cx, |s, cx| s.scroll_to_item(ix, cx))
    }

    /// First, Previous, Next or Last message.
    pub fn step_message(&mut self, step: MessageStep, cx: &mut Context<Self>) {
        let nav = self.message_nav(cx);
        let to = match step {
            MessageStep::First => (nav.count > 0).then_some(0),
            MessageStep::Previous => nav.previous,
            MessageStep::Next => nav.next,
            MessageStep::Last => nav.count.checked_sub(1),
        };
        if let Some(n) = to {
            self.go_to_message(n, cx);
        }
    }

    /// Stop keeping a message picked by the navigator: the transcript was scrolled by hand.
    fn unpin_message(&mut self, cx: &mut Context<Self>) {
        if self.message_pin.take().is_some() {
            cx.notify();
        }
    }

    // ---------- commands ----------

    /// Non-empty when this thread runs a real backend whose AI tool is blocked by the account guard.
    fn live_block_reason(&self, cx: &mut App) -> Option<String> {
        if self.held {
            return Some("Files are being put back. Send it again in a moment.".into());
        }
        match &self.backend {
            Some(Backend::Claude(_)) => crate::accounts::sync_blocked_reason(cx, AgentKind::Claude),
            Some(Backend::Acp(options)) => crate::accounts::sync_blocked_reason(cx, options.agent),
            _ => None,
        }
    }

    /// Whether a message sent now would be turned away.
    pub fn refuses(&self, cx: &mut App) -> bool {
        self.live_block_reason(cx).is_some()
    }

    /// Cached block reason for rendering the composer without re-reading disk on every frame.
    fn cached_block_reason(&self, cx: &App) -> Option<String> {
        match &self.backend {
            Some(Backend::Claude(_)) => crate::accounts::cached_block_reason(cx, AgentKind::Claude),
            Some(Backend::Acp(options)) => crate::accounts::cached_block_reason(cx, options.agent),
            _ => None,
        }
    }

    /// Immediately terminate any running Claude process on this thread (called when the account
    /// guard detects a conflict or login drift so no further turns can use the wrong account).
    pub fn stop_claude_process(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.backend, Some(Backend::Claude(_))) || self.agent.is_none() {
            return;
        }
        self.cut_turn_short(cx);
        self.agent = None;
        self._pump = None;
        crate::usage::Usage::finish_refresh(cx, &self.usage_key());
        self.end_orphaned_shells();
        self.current_text = None;
        self.cost_usd += std::mem::take(&mut self.cost_estimate);
        self.status = Status::Idle;
        self.making_way = false;
        for message in std::mem::take(&mut self.waiting) {
            self.give_back(message);
        }
        cx.emit(ThreadChanged);
        cx.notify();
    }

    /// Update the Claude config directory when the user edits this thread's account in Settings.
    /// Any running Claude process is stopped so the next turn uses the updated directory.
    pub fn update_claude_config_dir(&mut self, config_dir: Option<PathBuf>, cx: &mut Context<Self>) {
        if let Some(Backend::Claude(options)) = &mut self.backend {
            options.config_dir = config_dir;
        }
        self.stop_claude_process(cx);
    }

    /// Send what's in the prompt box, after any tool calls it asks about and with any
    /// attached images.
    pub fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.prompt.read(cx).value().trim().to_string();
        if typed.is_empty() && self.attachments.is_empty() && self.quotes.is_empty() {
            return;
        }
        if let Some((kind, prompt)) = crate::council::parse(&typed) {
            self.mention = None;
            self.command_picker = None;
            self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
            cx.emit(ThreadAction::Council(kind, prompt.to_owned()));
            cx.notify();
            return;
        }
        if let Some(reason) = self.live_block_reason(cx) {
            // On a fresh thread, keep `is_fresh()` true (the composer card already displays the
            // blocked banner) so the user can still switch this thread to another AI tool.
            if !self.is_fresh() {
                self.notice(NoticeKind::Error, reason, cx);
            }
            cx.notify();
            return;
        }
        if let Some(question) = crate::side_question::parse(&typed) {
            self.mention = None;
            self.command_picker = None;
            self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
            if !question.is_empty() {
                self.ask_on_the_side(question, cx);
            }
            // The dialog reads the thread, so it opens once this update is over.
            let thread = cx.entity();
            window.defer(cx, move |window, cx| crate::side_question::open(&thread, window, cx));
            cx.notify();
            return;
        }
        // TJ's own commands never reach the agent; anything quoted or attached stays for later.
        let watch = crate::watch::parse(&typed);
        if let Some(Err(usage)) = watch {
            self.tell(usage, cx);
            return;
        }
        let own = if let Some(Ok(target)) = watch {
            Some(ThreadAction::Watch(target))
        } else if typed.eq_ignore_ascii_case("/resume") {
            Some(ThreadAction::Resume)
        } else {
            typed.eq_ignore_ascii_case("/rewind").then_some(ThreadAction::Rewind(None))
        };
        if let Some(action) = own {
            self.mention = None;
            self.command_picker = None;
            self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
            cx.emit(action);
            cx.notify();
            return;
        }
        let mut parts: Vec<String> = self.quotes.drain(..).map(|quote| quote.text).collect();
        parts.extend((!typed.is_empty()).then_some(typed));
        let text = parts.join("\n\n");
        let attachments = std::mem::take(&mut self.attachments);
        self.mention = None;
        self.command_picker = None;
        self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
        self.send_with(&text, attachments, cx);
    }

    /// Send `text` as the next user message.
    pub fn send(&mut self, text: &str, cx: &mut Context<Self>) {
        self.send_with(text, Vec::new(), cx);
    }

    fn send_with(&mut self, text: &str, attachments: Vec<Attachment>, cx: &mut Context<Self>) {
        if let Some(reason) = self.live_block_reason(cx) {
            if !self.is_fresh() {
                self.notice(NoticeKind::Error, reason, cx);
            }
            cx.notify();
            return;
        }
        cx.emit(ThreadSent);
        if self.title.is_none() {
            self.title = Some(if text.is_empty() { "Image".into() } else { title_from(text) });
        }
        // The agent is busy: the message waits until it takes it in.
        if self.status != Status::Idle && self.agent.is_some() && self.summarizing.is_none() {
            self.wait(text, attachments, cx);
            return;
        }
        self.take_in(text, &attachments, cx);
        self.dispatch(text, attachments.into_iter().map(|a| a.image).collect(), cx);
    }

    /// The agent goes to work: keep the project's files as they are now, to go back to and to
    /// show what the turn changed. The snapshot is taken on the side; the agent has yet to read
    /// the message, so its first edit comes later.
    fn begin_turn(&mut self, cx: &mut Context<Self>) {
        if self.replaying || self.turn.is_some() || self.log.is_none() {
            return;
        }
        let Some(thread) = self.files_dir.as_ref().and_then(|d| d.file_stem()).map(|s| s.to_string_lossy()) else {
            return;
        };
        let id = crate::rewind::new_turn(&thread);
        self.write(Record::TurnStart { id: id.clone() });
        self.snapshot(&id, crate::rewind::Moment::Start, cx);
        self.turn = Some(id);
    }

    /// The agent went away: whatever changes from here on isn't its turn's.
    fn cut_turn_short(&mut self, cx: &mut Context<Self>) {
        if self.turn.is_some() {
            self.end_turn(cx);
        }
    }

    fn end_turn(&mut self, cx: &mut Context<Self>) {
        if self.replaying {
            return;
        }
        if let Some(id) = self.turn.take() {
            self.snapshot(&id, crate::rewind::Moment::End, cx);
        }
        let point = self.session_id.clone().map(|session| crate::rewind::Point {
            agent: self.agent_kind,
            account: self.account_id.clone(),
            session,
            message: self.last_message.clone(),
        });
        self.write(Record::TurnEnd { point });
    }

    fn snapshot(&self, turn: &str, moment: crate::rewind::Moment, cx: &mut Context<Self>) {
        let Some(dir) = self.backend.as_ref().and_then(Backend::cwd) else { return };
        let turn = turn.to_owned();
        // No snapshot (a folder outside Git) only means files can't be put back later.
        cx.background_executor()
            .spawn(async move {
                let _ = crate::rewind::snapshot(&dir, &turn, moment);
            })
            .detach();
    }

    /// Put a message the agent is now answering into the conversation, and save it.
    fn take_in(&mut self, text: &str, attachments: &[Attachment], cx: &mut Context<Self>) {
        self.begin_turn(cx);
        let saved = self.save_images(attachments);
        self.push_prompt_row(text, attachments.iter().map(|a| a.preview.clone()).collect(), cx);
        // Sending goes back to the end, and follows the reply, even after reading back.
        self.message_pin = None;
        self.scroller.update(cx, |s, cx| s.scroll_to_end(cx));
        self.write(Record::Prompt { text: text.to_string(), images: saved });
        self.label_messages(cx);
    }

    /// Hold a message sent during a turn: the agent queues it if it can, and the thread shows
    /// it under the conversation until the agent takes it in.
    fn wait(&mut self, text: &str, attachments: Vec<Attachment>, cx: &mut Context<Self>) {
        let id = uuid::Uuid::new_v4().to_string();
        let images: Vec<_> = attachments.iter().map(|a| a.image.clone()).collect();
        let handed = match self.agent.as_ref().map(|agent| agent.queue_message(&id, text, &images)) {
            Some(Ok(handed)) => handed,
            Some(Err(err)) => {
                self.notice(NoticeKind::Error, format!("Could not send: {err:#}"), cx);
                self.given_back.push(text.to_string());
                self.attachments.extend(attachments);
                cx.notify();
                return;
            }
            None => false,
        };
        let text = text.to_string();
        self.waiting.push(Waiting { id, text, attachments, handed, sending_now: false, withdrawing: false });
        self.last_active = std::time::Instant::now();
        cx.notify();
    }

    /// Have the agent read the waiting message `id` now. Claude Code makes room in the turn
    /// itself; an agent that can't is stopped, and the message goes out when its turn ends.
    fn send_now(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(message) = self.waiting.iter_mut().find(|w| w.id == id && !w.sending_now && !w.withdrawing) else {
            return;
        };
        message.sending_now = true;
        let handed = message.handed;
        let Some(agent) = &self.agent else { return };
        let made_room = if handed { agent.send_now(id) } else { Ok(false) };
        let result = match made_room {
            Ok(true) => Ok(()),
            Ok(false) => agent.interrupt(),
            Err(err) => Err(err),
        };
        match result {
            Ok(()) => self.making_way = true,
            Err(err) => self.notice(NoticeKind::Error, format!("Could not send it now: {err:#}"), cx),
        }
        cx.notify();
    }

    /// The waiting message Ctrl+Enter sends now: the oldest that isn't already going.
    fn next_to_send_now(&self) -> Option<&Waiting> {
        self.waiting.iter().find(|w| !w.sending_now && !w.withdrawing)
    }

    /// The waiting message Up takes back to edit: the newest that isn't already going.
    fn next_to_edit(&self) -> Option<&Waiting> {
        self.waiting.iter().rev().find(|w| !w.sending_now && !w.withdrawing)
    }

    /// Up in an empty prompt box takes the newest waiting message back, as in Claude Code.
    fn edit_waiting_from_prompt(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.prompt.read(cx).value().is_empty() {
            return false;
        }
        let Some(id) = self.next_to_edit().map(|w| w.id.clone()) else { return false };
        self.edit_waiting(&id, cx);
        true
    }

    /// Take the waiting message `id` back into the prompt box to change it. One the agent holds
    /// comes back when it lets go of it (or joins the conversation, if it was already read).
    fn edit_waiting(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(ix) = self.waiting.iter().position(|w| w.id == id && !w.withdrawing) else { return };
        if !self.waiting[ix].handed {
            let message = self.waiting.remove(ix);
            self.give_back(message);
            cx.notify();
            return;
        }
        self.waiting[ix].withdrawing = true;
        if let Some(Err(err)) = self.agent.as_ref().map(|agent| agent.withdraw_message(id)) {
            self.waiting[ix].withdrawing = false;
            self.notice(NoticeKind::Error, format!("Could not take it back: {err:#}"), cx);
        }
        cx.notify();
    }

    /// Put a waiting message back in the prompt box, ahead of anything typed since.
    fn give_back(&mut self, message: Waiting) {
        self.given_back.push(message.text);
        self.attachments.extend(message.attachments);
    }

    /// Fill the prompt box with the messages given back since the last frame.
    fn restore_given_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.given_back.is_empty() {
            return;
        }
        let typed = self.prompt.read(cx).value().trim().to_string();
        let mut parts: Vec<String> =
            std::mem::take(&mut self.given_back).into_iter().filter(|text| !text.trim().is_empty()).collect();
        parts.extend((!typed.is_empty()).then_some(typed));
        self.prompt.update(cx, |p, cx| p.set_value(parts.join("\n\n"), window, cx));
    }

    /// Hand the message to the agent, after the handoff context if there is one. While the
    /// handoff summary is still being written, the message waits for it.
    fn dispatch(&mut self, text: &str, images: Vec<crate::agent::PromptImage>, cx: &mut Context<Self>) {
        if self.summarizing.is_some() {
            self.queued = Some((text.to_string(), images));
            self.status = Status::Running;
            cx.emit(ThreadChanged);
            cx.notify();
            return;
        }
        let message = match &self.handoff {
            Some(context) => format!("{context}\n\n{text}"),
            None => text.to_string(),
        };
        if let Err(err) = self.ensure_agent(cx).and_then(|agent| agent.send_message(&message, &images)) {
            self.notice(NoticeKind::Error, format!("Could not send: {err:#}"), cx);
            self.cut_turn_short(cx);
            self.status = Status::Idle;
            cx.emit(ThreadChanged);
            cx.notify();
            return;
        }
        if self.handoff_from.is_none() {
            self.handoff = None;
        }
        self.status = Status::Running;
        self.last_active = std::time::Instant::now();
        cx.emit(ThreadChanged);
        cx.notify();
    }

    // ---------- attachments and mentions ----------

    /// Where the agent runs, which is where mentions are relative to.
    fn project_dir(&self) -> PathBuf {
        self.backend.as_ref().and_then(Backend::cwd).unwrap_or_else(default_cwd)
    }

    /// Open, update or close the `@file` picker after the prompt text changed.
    fn update_mention(&mut self, cx: &mut Context<Self>) {
        // List the files as soon as anything is typed, so they're ready when an @ comes.
        if self.project_files.is_none() && !self.listing_files {
            self.list_project_files(cx);
        }
        let Some((_, query)) = self.mention_query(cx) else {
            if self.mention.take().is_some() {
                cx.notify();
            }
            return;
        };
        if self.mention.is_none() && !self.listing_files {
            self.list_project_files(cx);
        }
        let matches = self
            .project_files
            .as_ref()
            .map(|files| crate::composer::rank(files, &query, crate::composer::SHOWN))
            .unwrap_or_default();
        self.mention = Some(MentionPicker { matches, selected: 0 });
        cx.notify();
    }

    /// The `@query` before the cursor, if one is being typed.
    fn mention_query(&self, cx: &App) -> Option<(std::ops::Range<usize>, String)> {
        let prompt = self.prompt.read(cx);
        let tokens: Vec<_> = prompt.tokens().iter().map(|t| t.range()).collect();
        crate::composer::query_at(&prompt.value(), prompt.cursor(), &tokens)
    }

    /// List the project's files in the background, then refresh the picker's matches.
    fn list_project_files(&mut self, cx: &mut Context<Self>) {
        let dir = self.project_dir();
        self.listing_files = true;
        cx.spawn(async move |this, cx| {
            let files = cx.background_executor().spawn(async move { crate::composer::list_files(&dir) }).await;
            let _ = this.update(cx, |this: &mut ThreadView, cx| {
                this.listing_files = false;
                this.project_files = Some(Arc::new(files));
                if this.mention.is_some() {
                    this.update_mention(cx);
                }
            });
        })
        .detach();
    }

    fn move_mention(&mut self, by: isize, cx: &mut Context<Self>) -> bool {
        let Some(picker) = &mut self.mention else { return false };
        if picker.matches.is_empty() {
            return false;
        }
        let len = picker.matches.len() as isize;
        picker.selected = (picker.selected as isize + by).rem_euclid(len) as usize;
        cx.notify();
        true
    }

    // ---------- slash commands ----------

    /// The commands this thread can run: the live session's, else the workspace's list.
    fn commands(&self) -> &[crate::agent::SlashCommand] {
        if self.session_commands.is_empty() { &self.menus.commands } else { &self.session_commands }
    }

    /// The commands TJ runs itself, listed before the agent's and in place of any it has by the
    /// same name.
    fn local_commands() -> Vec<crate::agent::SlashCommand> {
        vec![
            crate::council::Kind::Plan.command(),
            crate::council::Kind::Review.command(),
            crate::agent::SlashCommand {
                name: "resume".into(),
                description: "Switch to another session in this project".into(),
                argument_hint: String::new(),
            },
            crate::side_question::command(),
            crate::agent::SlashCommand {
                name: "watch".into(),
                description: "Send this branch's pull request failures and comments to the agent".into(),
                argument_hint: "[number, link or off]".into(),
            },
            crate::agent::SlashCommand {
                name: "rewind".into(),
                description: "Go back to an earlier message, with its files, or fork from it".into(),
                argument_hint: String::new(),
            },
        ]
    }

    /// Open, update or close the `/command` picker after the prompt text changed.
    fn update_command_picker(&mut self, cx: &mut Context<Self>) {
        let query = {
            let prompt = self.prompt.read(cx);
            crate::composer::command_query(&prompt.value(), prompt.cursor()).map(|(_, query)| query)
        };
        let Some(query) = query else {
            if self.command_picker.take().is_some() {
                cx.notify();
            }
            return;
        };
        // Typing re-ranks the list, so the highlight goes back to the best match.
        let mut commands = Self::local_commands();
        let agent: Vec<_> = self
            .commands()
            .iter()
            .filter(|c| !commands.iter().any(|l| l.name.eq_ignore_ascii_case(&c.name)))
            .cloned()
            .collect();
        commands.extend(agent);
        let matches = crate::composer::rank_commands(&commands, &query, COMMANDS_SHOWN);
        self.command_picker = Some(CommandPicker { matches, selected: 0, query });
        cx.notify();
    }

    fn move_command(&mut self, by: isize, cx: &mut Context<Self>) -> bool {
        let Some(picker) = &mut self.command_picker else { return false };
        if picker.matches.is_empty() {
            return false;
        }
        let len = picker.matches.len() as isize;
        picker.selected = (picker.selected as isize + by).rem_euclid(len) as usize;
        cx.notify();
        true
    }

    /// Put the picked command in place of the first word, then a space for its arguments.
    /// False when there was nothing to pick, or (with `send_if_typed`, for Enter) when the
    /// command is already typed out in full, so Enter sends it.
    fn accept_command(&mut self, send_if_typed: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(picker) = &self.command_picker else { return false };
        let Some(command) = picker.matches.get(picker.selected).cloned() else { return false };
        if send_if_typed && picker.query.eq_ignore_ascii_case(&command.name) {
            self.command_picker = None;
            return false;
        }
        let range = {
            let prompt = self.prompt.read(cx);
            crate::composer::command_query(&prompt.value(), prompt.cursor()).map(|(range, _)| range)
        };
        let Some(range) = range else {
            self.command_picker = None;
            return false;
        };
        let name = format!("/{}", command.name);
        self.prompt.update(cx, |prompt, cx| {
            // Replacing just the word keeps the rest, mentions included, and the undo history.
            let spaced = prompt.value()[range.end..].starts_with(char::is_whitespace);
            prompt.set_selected_range(range, cx);
            prompt.replace(if spaced { name.clone() } else { format!("{name} ") }, window, cx);
            let after = name.len() + 1;
            prompt.set_selected_range(after..after, cx);
        });
        self.command_picker = None;
        cx.notify();
        true
    }

    /// Put the picked file in place of the `@query`. False when there was nothing to pick.
    /// While the files are still being listed (the first mention), the key is held (true):
    /// sending a half-typed mention would be the wrong guess.
    fn accept_mention(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.mention.is_some() && self.project_files.is_none() {
            return true;
        }
        let Some(path) = self.mention.as_ref().and_then(|p| p.matches.get(p.selected).cloned()) else {
            return false;
        };
        let Some((range, _)) = self.mention_query(cx) else {
            self.mention = None;
            return false;
        };
        self.insert_mention(Some(range), &path, window, cx);
        self.mention = None;
        cx.notify();
        true
    }

    /// Insert `@path` as one token (shown as a chip, deleted as one), then a space. Replaces
    /// `range`, or the selection.
    fn insert_mention(
        &mut self,
        range: Option<std::ops::Range<usize>>,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = crate::composer::mention_text(path);
        let token =
            gpui_kit::component::input::InlineToken::new(path.to_string(), text.clone()).with_label(path.to_string());
        self.prompt.update(cx, |prompt, cx| {
            let placed = match range {
                Some(range) => prompt.replace_range_with_token(range, token, window, cx),
                None => prompt.replace_with_token(token, window, cx),
            };
            if placed.is_err() {
                prompt.insert(text, window, cx);
            }
            prompt.insert(" ", window, cx);
        });
    }

    /// Ask for files to attach (images) or mention (anything else).
    fn pick_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                let _ = this.update_in(cx, |this, window, cx| this.add_files(paths, window, cx));
            }
        })
        .detach();
    }

    /// Dropped or picked files: images are attached, other files are mentioned.
    fn add_files(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let project = self.project_dir();
        for path in paths {
            if crate::composer::is_image(&path) {
                match std::fs::read(&path) {
                    Ok(bytes) => self.attach_image(bytes, cx),
                    Err(err) => self.notice(NoticeKind::Error, format!("Could not read {}: {err}", path.display()), cx),
                }
            } else {
                let mention = crate::composer::mention_path(&path, &project);
                self.insert_mention(None, &mention, window, cx);
            }
        }
        self.prompt.update(cx, |p, cx| p.focus(window, cx));
    }

    /// Prepare an image in the background (large ones are scaled down), then attach it.
    fn attach_image(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let prepared = cx.background_executor().spawn(async move { crate::composer::prepare_image(bytes) }).await;
            let _ = this.update(cx, |this: &mut ThreadView, cx| match prepared {
                Ok(image) => {
                    let preview =
                        Arc::new(gpui_kit::Image::from_bytes(image_format(&image.media_type), image.data.to_vec()));
                    this.attachments.push(Attachment { image, preview });
                    cx.notify();
                }
                Err(err) => this.notice(NoticeKind::Error, format!("Could not attach the image: {err:#}"), cx),
            });
        })
        .detach();
    }

    /// Ctrl+V with an image on the clipboard attaches it. The text box ignores clipboards
    /// without text, so this only has to take the images. On Wayland the clipboard is read
    /// asynchronously, so the text box pastes any text by itself, and this attaches any
    /// images once they arrive.
    fn paste_images(&mut self, cx: &mut Context<Self>) -> bool {
        fn images(item: &gpui_kit::ClipboardItem) -> Vec<Vec<u8>> {
            if item.text().is_some() {
                return Vec::new();
            }
            item.entries()
                .iter()
                .filter_map(|e| match e {
                    gpui_kit::ClipboardEntry::Image(image) => Some(image.bytes().to_vec()),
                    _ => None,
                })
                .collect()
        }
        if let Some(item) = cx.read_from_clipboard() {
            let found = images(&item);
            let any = !found.is_empty();
            for bytes in found {
                self.attach_image(bytes, cx);
            }
            return any;
        }
        let read = cx.read_from_clipboard_async();
        cx.spawn(async move |this, cx| {
            if let Ok(Some(item)) = read.await {
                let _ = this.update(cx, |this: &mut ThreadView, cx| {
                    for bytes in images(&item) {
                        this.attach_image(bytes, cx);
                    }
                });
            }
        })
        .detach();
        false
    }

    fn remove_attachment(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.attachments.len() {
            self.attachments.remove(ix);
            cx.notify();
        }
    }

    /// Add the tool call in row `ix` to the prompt box (once), and put the keyboard there.
    fn quote_tool(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Row::Tool(tool)) = self.rows.get(ix) else { return };
        if !self.quotes.iter().any(|quote| quote.tool_id.as_ref() == Some(&tool.id)) {
            let summary = tool_card::header_summary(&tool.name, &tool.input, &tool.summary, &self.project_dir());
            self.quotes.push(Quote {
                tool_id: Some(tool.id.clone()),
                icon: tool_card::kind(&tool.name).1,
                label: format!("{} · {}", tool_card::title(&tool.name), truncate(&summary, 60)),
                text: tool_card::quote(&tool.name, &tool.input, &summary),
            });
        }
        self.prompt.update(cx, |p, cx| p.focus(window, cx));
        cx.notify();
    }

    /// Add `text` to the prompt box as a chip that reads `label` (the next message carries
    /// it), and put the keyboard there.
    pub fn add_quote(
        &mut self,
        icon: gpui_kit::assets::IconName,
        label: String,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.quotes.push(Quote { tool_id: None, icon, label, text });
        self.prompt.update(cx, |p, cx| p.focus(window, cx));
        cx.notify();
    }

    /// The chips in the prompt box, and what each carries.
    #[cfg(test)]
    pub fn quote_parts(&self) -> (Vec<String>, Vec<String>) {
        self.quotes.iter().map(|q| (q.label.clone(), q.text.clone())).unzip()
    }

    fn remove_quote(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.quotes.len() {
            self.quotes.remove(ix);
            cx.notify();
        }
    }

    /// Save attached images next to the transcript, so a reopened thread still shows them.
    /// Gives the saved file names (none when the thread isn't saved).
    fn save_images(&self, attachments: &[Attachment]) -> Vec<String> {
        let Some(dir) = &self.files_dir else { return Vec::new() };
        if attachments.is_empty() || std::fs::create_dir_all(dir).is_err() {
            return Vec::new();
        }
        attachments
            .iter()
            .filter_map(|a| {
                let name = format!("{}.{}", uuid::Uuid::new_v4(), crate::composer::extension(&a.image.media_type));
                std::fs::write(dir.join(&name), a.image.data.as_slice()).ok().map(|_| name)
            })
            .collect()
    }

    /// Save the pictures a tool returned beside the transcript, keeping only their file names
    /// in the event. Without a files folder (demos, tests) they stay in the event.
    fn save_tool_images(&self, images: &mut [crate::agent::ToolImage]) {
        use base64::Engine as _;
        let Some(dir) = &self.files_dir else { return };
        for image in images.iter_mut().filter(|i| i.file.is_none() && !i.data.is_empty()) {
            let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&image.data) else { continue };
            if std::fs::create_dir_all(dir).is_err() {
                return;
            }
            let name = format!("{}.{}", uuid::Uuid::new_v4(), crate::composer::extension(&image.media_type));
            if std::fs::write(dir.join(&name), bytes).is_ok() {
                image.file = Some(name);
                image.data.clear();
            }
        }
    }

    /// A tool's picture, from its saved file or the bytes still in the event.
    fn tool_image(&self, image: &crate::agent::ToolImage) -> Option<tool_card::Picture> {
        use base64::Engine as _;
        let bytes = match &image.file {
            Some(name) => std::fs::read(self.files_dir.as_ref()?.join(name)).ok()?,
            None => base64::engine::general_purpose::STANDARD.decode(&image.data).ok()?,
        };
        tool_card::picture(&image.media_type, bytes)
    }

    /// Images saved with a message, to send again.
    pub fn load_attachments(&self, names: &[String]) -> Vec<Attachment> {
        let Some(dir) = &self.files_dir else { return Vec::new() };
        names
            .iter()
            .filter_map(|name| {
                let data = Arc::new(std::fs::read(dir.join(name)).ok()?);
                let extension = name.rsplit('.').next().unwrap_or("png");
                let media_type = format!("image/{}", if extension == "jpg" { "jpeg" } else { extension });
                let preview = Arc::new(gpui_kit::Image::from_bytes(image_format(&media_type), data.to_vec()));
                Some(Attachment { image: crate::agent::PromptImage { media_type, data }, preview })
            })
            .collect()
    }

    /// Add a record the workspace makes.
    pub fn append(&mut self, record: Record) {
        self.write(record);
    }

    /// Say something in the conversation that isn't the agent's.
    pub fn tell(&mut self, text: String, cx: &mut Context<Self>) {
        self.notice(NoticeKind::Info, text, cx);
        cx.notify();
    }

    fn load_saved_image(&self, name: &str) -> Option<Arc<gpui_kit::Image>> {
        let bytes = std::fs::read(self.files_dir.as_ref()?.join(name)).ok()?;
        let format = image_format(&format!("image/{}", name.rsplit('.').next().unwrap_or("png")));
        Some(Arc::new(gpui_kit::Image::from_bytes(format, bytes)))
    }

    /// The prompt box, with picked mentions shown as chips.
    fn prompt_box(&self, appearance: bool, cx: &App) -> Textarea {
        // A tint of the primary colour: the accent can match the card in light themes.
        let (chip, chip_fg) = (cx.theme().primary.opacity(0.16), cx.theme().foreground);
        Textarea::new(&self.prompt).appearance(appearance).token(move |token, _, _| {
            h_flex()
                .gap_1()
                .px_1()
                .rounded_sm()
                .bg(chip)
                .text_color(chip_fg)
                .child(gpui_kit::component::Icon::new(gpui_kit::assets::IconName::File).xsmall())
                .child(token.token().label().clone())
        })
    }

    /// The composer's outer box: it takes the picker's keys while it's open, pasted images,
    /// and dropped files, and shows the picker above itself.
    fn composer_frame(&self, cx: &mut Context<Self>) -> Div {
        use gpui_kit::component::input::{Enter, Escape, IndentInline, MoveDown, MoveUp, Paste};
        let primary = cx.theme().primary;
        v_flex()
            .relative()
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                if this.move_mention(-1, cx) || this.move_command(-1, cx) || this.edit_waiting_from_prompt(cx) {
                    cx.stop_propagation();
                } else {
                    this.recall_when_stuck(true, window, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                if this.move_mention(1, cx) || this.move_command(1, cx) {
                    cx.stop_propagation();
                } else {
                    this.recall_when_stuck(false, window, cx);
                }
            }))
            // Enter picks the highlighted mention or command; a command already typed in full
            // is sent instead.
            .capture_action(cx.listener(|this, enter: &Enter, window, cx| {
                if !enter.shift && (this.accept_mention(window, cx) || this.accept_command(true, window, cx)) {
                    cx.stop_propagation();
                }
            }))
            // Tab picks a mention or command too; otherwise it stays in the prompt box (it
            // never moves focus).
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                if this.accept_mention(window, cx) || this.accept_command(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            // Escape closes a picker; with none open it stops the agent, as in Claude Code.
            .capture_action(cx.listener(|this, _: &Escape, _, cx| {
                if this.mention.take().is_some() || this.command_picker.take().is_some() {
                    cx.notify();
                    cx.stop_propagation();
                } else if this.status != Status::Idle {
                    this.interrupt(cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Paste, _, cx| {
                if this.paste_images(cx) {
                    cx.stop_propagation();
                }
            }))
            .on_drop(cx.listener(|this, paths: &gpui_kit::ExternalPaths, window, cx| {
                this.add_files(paths.paths().to_vec(), window, cx)
            }))
            .drag_over::<gpui_kit::ExternalPaths>(move |style, _, _, _| style.border_color(primary))
            .children(self.render_mention_picker(cx))
            .children(self.render_command_picker(cx))
    }

    /// Up on the prompt's top row recalls the message sent before, Down on its bottom row the
    /// one after (or what was being typed), as in Claude Code. The prompt box moves the caret
    /// first, wrapped lines included; when it didn't move, it was on that row. A recalled
    /// message starts with the caret at its start going up and at its end going down, so the
    /// next press keeps walking.
    fn recall_when_stuck(&mut self, older: bool, window: &mut Window, cx: &mut Context<Self>) {
        let caret = self.prompt.read(cx).selected_range();
        if !caret.is_empty() {
            return;
        }
        cx.defer_in(window, move |this, window, cx| {
            let prompt = this.prompt.read(cx);
            if prompt.selected_range() != caret {
                return;
            }
            let recalled = if older { this.history.older(&prompt.value()) } else { this.history.newer() };
            let Some(text) = recalled else { return };
            this.prompt.update(cx, |prompt, cx| {
                prompt.set_value(text.as_str(), window, cx);
                if !older {
                    prompt.set_selected_range(text.len()..text.len(), cx);
                }
            });
            // A recalled `/command` or `@mention` doesn't open its picker: the next Up or
            // Down keeps walking the history.
            this.mention = None;
            this.command_picker = None;
            cx.notify();
        });
    }

    /// What goes with the next message, each with a remove button: the tool calls it asks
    /// about as chips, and thumbnails of its images.
    fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() && self.quotes.is_empty() {
            return None;
        }
        use gpui_kit::{assets::IconName, component::Icon};
        let (border, bg) = (cx.theme().border, cx.theme().background);
        let (chip, muted) = (cx.theme().primary.opacity(0.16), cx.theme().muted_foreground);
        Some(
            h_flex()
                .flex_wrap()
                .items_end()
                .gap_2()
                .children(self.quotes.iter().enumerate().map(|(ix, quote)| {
                    h_flex()
                        .gap_1p5()
                        .max_w_full()
                        .pl_2()
                        .pr_1()
                        .py_0p5()
                        .rounded_md()
                        .bg(chip)
                        .text_sm()
                        .child(Icon::new(quote.icon).xsmall())
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(quote.label.clone()),
                        )
                        .child(
                            div()
                                .id(("remove-quote", ix))
                                .test_support()
                                .flex_shrink_0()
                                .rounded_sm()
                                .p_0p5()
                                .cursor_pointer()
                                .hover(move |el| el.bg(muted.opacity(0.2)))
                                .child(Icon::new(IconName::X).xsmall().text_color(muted))
                                .on_click(cx.listener(move |this, _, _, cx| this.remove_quote(ix, cx))),
                        )
                }))
                .children(self.attachments.iter().enumerate().map(|(ix, a)| {
                    div()
                        .relative()
                        .size_16()
                        .rounded_md()
                        .overflow_hidden()
                        .border_1()
                        .border_color(border)
                        .child(gpui_kit::img(a.preview.clone()).size_full().object_fit(gpui_kit::ObjectFit::Cover))
                        .child(
                            div()
                                .id(("remove-attachment", ix))
                                .test_support()
                                .absolute()
                                .top_0p5()
                                .right_0p5()
                                .size_4()
                                .rounded_full()
                                .bg(bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .child(gpui_kit::component::Icon::new(gpui_kit::assets::IconName::X).xsmall())
                                .on_click(cx.listener(move |this, _, _, cx| this.remove_attachment(ix, cx))),
                        )
                }))
                .into_any_element(),
        )
    }

    /// The `@file` picker, floating just above the composer.
    fn render_mention_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.mention.as_ref()?;
        let theme = cx.theme();
        let (popover, border, muted, selected_bg) = (theme.popover, theme.border, theme.muted_foreground, theme.accent);
        let empty = match &self.project_files {
            None => Some("Listing files…"),
            Some(_) if picker.matches.is_empty() => Some("No matching files"),
            Some(_) => None,
        };
        let list = v_flex()
            .absolute()
            .bottom_full()
            .left_0()
            .right_0()
            .mb_1()
            .p_1()
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(popover)
            .shadow_md()
            .when_some(empty, |el, text| el.child(div().px_2().py_1().text_sm().text_color(muted).child(text)))
            .children(picker.matches.iter().enumerate().map(|(ix, path)| {
                let (dir, name) = match path.rsplit_once('/') {
                    Some((dir, name)) => (dir.to_string(), name.to_string()),
                    None => (String::new(), path.clone()),
                };
                h_flex()
                    .id(("mention", ix))
                    .test_support()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(ix == picker.selected, |el| el.bg(selected_bg))
                    .child(gpui_kit::component::Icon::new(gpui_kit::assets::IconName::File).xsmall())
                    .child(name)
                    .child(div().text_xs().text_color(muted).truncate().child(dir))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(picker) = &mut this.mention {
                            picker.selected = ix;
                        }
                        this.accept_mention(window, cx);
                    }))
            }));
        Some(gpui_kit::deferred(list).with_priority(1).into_any_element())
    }

    /// The `/command` picker, floating just above the composer: each command's name, what it
    /// takes, and its description on one line.
    fn render_command_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.command_picker.as_ref()?;
        let theme = cx.theme();
        let (popover, border, muted, selected_bg) = (theme.popover, theme.border, theme.muted_foreground, theme.accent);
        let mono = theme.mono_font_family.clone();
        let empty = match self.commands().is_empty() && picker.matches.is_empty() {
            true => Some(format!(
                "{} hasn't listed its commands yet. They show once it has started.",
                self.agent_kind.label()
            )),
            false if picker.matches.is_empty() => Some("No matching commands. Enter sends it as typed.".into()),
            false => None,
        };
        let list = v_flex()
            .id("command-picker")
            .absolute()
            .bottom_full()
            .left_0()
            .right_0()
            .mb_1()
            .p_1()
            .max_h(px(320.))
            .overflow_y_scroll()
            .track_scroll(&self.command_scroll)
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(popover)
            .shadow_md()
            .when_some(empty, |el, text| el.child(div().px_2().py_1().text_sm().text_color(muted).child(text)))
            .children(picker.matches.iter().enumerate().map(|(ix, command)| {
                h_flex()
                    .id(("command", ix))
                    .test_support()
                    .flex_shrink_0()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(ix == picker.selected, |el| el.bg(selected_bg))
                    .child(div().flex_shrink_0().font_family(mono.clone()).child(format!("/{}", command.name)))
                    .when(!command.argument_hint.is_empty(), |el| {
                        el.child(div().flex_shrink_0().text_xs().text_color(muted).child(command.argument_hint.clone()))
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_xs()
                            .text_color(muted)
                            .truncate()
                            .child(command.description.clone()),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(picker) = &mut this.command_picker {
                            picker.selected = ix;
                        }
                        this.accept_command(false, window, cx);
                    }))
            }));
        self.command_scroll.scroll_to_item(picker.selected);
        Some(gpui_kit::deferred(list).with_priority(1).into_any_element())
    }

    /// An update for an earlier prompt can arrive after the next turn has started.
    pub fn overview_is_live(&self) -> bool {
        self.status == Status::Running && self.latest_prompt_mark > 0 && self.overview_mark >= self.latest_prompt_mark
    }

    pub fn overview_now(&self) -> Option<&str> {
        self.overview.now.as_deref().filter(|_| self.overview_is_live())
    }

    /// Threads that run a real agent keep an overview (scripted ones don't).
    fn writes_overview(&self) -> bool {
        matches!(self.backend, Some(Backend::Claude(_) | Backend::Acp(_)))
    }

    /// The helper's refresh, on a manual request or at the end of a turn the agent didn't close
    /// with its own `overview_update`. At most one runs at a time.
    pub fn update_overview(&mut self, cx: &mut Context<Self>) {
        if self.replaying || !self.writes_overview() || self.plain.len() <= self.overview_mark {
            return;
        }
        if self.overview_busy {
            self.overview_again = true;
            return;
        }
        let Some((target, cwd)) = self.backend.as_ref().and_then(|b| b.helper(crate::helper::Job::Overview, cx)) else {
            return;
        };
        let mark = self.plain.len();
        let delta = self.plain[self.overview_mark..].join("\n\n");
        let current = self.overview.clone();
        let version = self.overview_version;
        self.overview_busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result =
                cx.background_executor().spawn(async move { overview::write(&target, &cwd, &current, &delta) }).await;
            let _ = this.update(cx, |t: &mut ThreadView, cx| {
                t.overview_busy = false;
                match result {
                    // The agent's own update while the helper ran is newer.
                    Ok(_) if t.overview_version != version => {}
                    Ok(overview) => t.apply_overview(overview, mark, cx),
                    // Not worth a notice: the next turn tries again with a larger delta.
                    Err(err) => eprintln!("tj: overview update failed: {err:#}"),
                }
                if std::mem::take(&mut t.overview_again) {
                    t.update_overview(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Take a new overview covering `plain[..mark]`, and save it.
    pub fn apply_overview(&mut self, overview: Overview, mark: usize, cx: &mut Context<Self>) {
        if let Some(title) = overview.title.as_ref().filter(|_| !self.named) {
            self.title = Some(title.clone());
        }
        self.overview = overview.clone();
        self.overview_mark = mark;
        self.overview_version += 1;
        self.write(Record::Overview { overview, mark });
        cx.emit(ThreadChanged);
        cx.notify();
    }

    fn push_prompt_row(&mut self, text: &str, images: Vec<Arc<gpui_kit::Image>>, cx: &mut Context<Self>) {
        let count = images.len();
        let body = cx.new(|cx| TextViewState::markdown(text, cx).selectable(true));
        self.push_row(Row::User(body, text.to_string().into(), images), cx);
        self.history.push(text);
        self.plain.push(match count {
            0 => format!("User: {text}"),
            n => format!("User: {text} [{n} image{}]", if n == 1 { "" } else { "s" }),
        });
        self.overview_by_agent = false;
        self.latest_prompt_mark = self.plain.len();
        self.plain_current = None;
        self.current_text = None;
    }

    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        // Stop a message that is still waiting for the handoff summary: it is not sent.
        if self.queued.take().is_some() {
            self.status = Status::Idle;
            self.notice(NoticeKind::Info, "Stopped. That message was not sent.", cx);
            cx.emit(ThreadChanged);
            return;
        }
        // Messages waiting for the turn come back to the prompt box, as in Claude Code.
        for message in std::mem::take(&mut self.waiting) {
            match &self.agent {
                Some(agent) if message.handed => {
                    if message.withdrawing || agent.withdraw_message(&message.id).is_ok() {
                        self.waiting.push(Waiting { withdrawing: true, ..message });
                    } else {
                        self.give_back(message);
                    }
                }
                _ => self.give_back(message),
            }
        }
        cx.notify();
        if let Some(agent) = &self.agent {
            match agent.interrupt() {
                Ok(()) => self.interrupted = self.status != Status::Idle,
                Err(err) => self.notice(NoticeKind::Error, format!("Could not stop: {err:#}"), cx),
            }
        }
    }

    pub fn set_mode(&mut self, mode: PermissionMode, cx: &mut Context<Self>) {
        if self.agent_kind != AgentKind::Claude
            && self.agent.is_some()
            && self.status != Status::Idle
            && mode != self.mode
        {
            let agent = self.agent_kind.label();
            let text = if mode == PermissionMode::FullAccess && self.agent_kind == AgentKind::Codex {
                "Full access from now on: TJ approves whatever Codex asks. Codex's sandbox and reviews end with your next message.".into()
            } else if mode == PermissionMode::FullAccess {
                format!("Full access from now on: TJ approves whatever {agent} asks.")
            } else if self.agent_kind == AgentKind::Codex {
                format!(
                    "Requested {}. Codex manages permissions and may still ask for approval.",
                    self.mode_choice(mode).name
                )
            } else {
                format!(
                    "{agent} uses {} from your next message. This turn keeps the mode it started with.",
                    self.mode_choice(mode).name
                )
            };
            self.notice(NoticeKind::Info, text, cx);
        }
        self.mode = mode;
        if let Some(backend) = &mut self.backend {
            backend.set_permission_mode(mode);
        }
        if let Some(agent) = &self.agent
            && let Err(err) = agent.set_permission_mode(mode)
        {
            self.notice(NoticeKind::Error, format!("Could not change mode: {err:#}"), cx);
        }
        cx.emit(ThreadChanged);
        cx.notify();
    }

    /// Answer the approval card in row `ix`.
    pub fn decide(&mut self, ix: usize, decision: Decision, cx: &mut Context<Self>) {
        let Some(Row::Approval(row)) = self.rows.get_mut(ix) else { return };
        if row.outcome.is_some() {
            return;
        }
        let decision = match decision {
            Decision::Decline { .. } => {
                let feedback = row.feedback.as_ref().map(|f| f.read(cx).value().trim().to_string()).unwrap_or_default();
                Decision::Decline { feedback: (!feedback.is_empty()).then_some(feedback) }
            }
            other => other,
        };
        let is_question = matches!(row.kind, ApprovalKind::Question(_));
        let is_plan = matches!(row.kind, ApprovalKind::Plan(_));
        let elicitation = match &row.kind {
            ApprovalKind::Elicitation(card) => Some((card.server.clone(), card.url.is_some())),
            _ => None,
        };
        let outcome = match &decision {
            Decision::Approve => "Approved".to_string(),
            Decision::ApproveForSession => "Approved for this session".to_string(),
            Decision::Decline { .. } if is_question => "Skipped".to_string(),
            Decision::Decline { .. } if is_plan => "Kept planning".to_string(),
            Decision::Decline { .. } => "Declined".to_string(),
            Decision::Cancel => "Cancelled the turn".to_string(),
            Decision::Answer { answers } => {
                format!("Answered: {}", answers.values().cloned().collect::<Vec<_>>().join("; "))
            }
            Decision::StartPlan { accept_edits: true } => "Started, accepting edits".to_string(),
            Decision::StartPlan { accept_edits: false } => "Started, asking first".to_string(),
            Decision::Elicit { action, .. } => match (action, elicitation.as_ref().is_some_and(|(_, url)| *url)) {
                (ElicitAction::Accept, true) => "Opened the link".to_string(),
                (ElicitAction::Accept, false) => "Submitted".to_string(),
                (ElicitAction::Decline, _) => "Declined".to_string(),
                (ElicitAction::Cancel, _) => "Cancelled".to_string(),
            },
        };
        row.outcome = Some(outcome.clone());
        let request = row.request.clone();
        // The call starts running now; the wait for this answer isn't part of how long it took.
        if let Some(tool_ix) = request.tool_use_id.as_deref().and_then(|id| self.tool_row(id))
            && let Row::Tool(tool) = &mut self.rows[tool_ix]
        {
            tool.started = tool.started.map(|_| std::time::Instant::now());
        }
        self.write(Record::Decision { request_id: request.id.clone(), outcome: outcome.clone() });
        if let Decision::Answer { answers } = &decision {
            for (question, answer) in answers {
                self.plain.push(format!("(User answered \"{question}\": {answer})"));
            }
        }
        if is_plan {
            self.plain.push(format!("(User: {outcome})"));
        }
        if let Some((server, _)) = &elicitation {
            self.plain.push(format!("({server} asked the user for input. User: {outcome})"));
        }
        // Approving a plan leaves plan mode; show the mode the session now runs in.
        if let Decision::StartPlan { accept_edits } = &decision {
            let mode = if *accept_edits { PermissionMode::AcceptEdits } else { PermissionMode::Ask };
            self.mode = mode;
            if let Some(backend) = &mut self.backend {
                backend.set_permission_mode(mode);
            }
        }
        if let Some(agent) = &self.agent
            && let Err(err) = agent.respond(&request, decision)
        {
            self.notice(NoticeKind::Error, format!("Could not answer: {err:#}"), cx);
        }
        self.last_active = std::time::Instant::now();
        if !self.has_pending_approval() && self.status == Status::AwaitingApproval {
            self.status = Status::Running;
        }
        cx.emit(ThreadChanged);
        self.remeasure(ix, cx);
        if is_question && let Some(next) = self.waiting_question() {
            self.remeasure(next, cx);
        }
    }

    /// Open a Bash card in the activity dialog, where all of its command and output can be
    /// read, with the thread's other commands a step away.
    fn expand_tool(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Row::Tool(tool)) = self.rows.get(ix) else { return };
        let id = tool.id.clone();
        self.open_activity(&id, window, cx);
    }

    /// The thread's background shells and subagents (`tasks`), or else its ordinary shell
    /// commands, oldest first.
    pub fn activity(&self, tasks: bool) -> Vec<activity::Item> {
        self.rows
            .iter()
            .filter_map(|row| match row {
                Row::Tool(tool) => activity_item(tool).filter(|item| item.kind.is_task() == tasks),
                _ => None,
            })
            .collect()
    }

    /// Everything the activity dialog shows for tool call `id`.
    pub fn activity_detail(&self, id: &str) -> Option<activity::Detail> {
        let Row::Tool(tool) = &self.rows[self.tool_row(id)?] else { return None };
        let item = activity_item(tool)?;
        let text = |key: &str| tool.input.get(key).and_then(Value::as_str).map(str::to_owned);
        let sub = tool.subagent.as_ref();
        let report = sub.and_then(|s| s.summary.clone());
        let mut log = sub.map(|s| s.log.clone()).unwrap_or_default();
        // The subagent's last message is usually its report, which has a section of its own.
        if let (Some(last), Some(report)) = (log.last(), &report)
            && report.trim().starts_with(last.trim_end_matches('…'))
        {
            log.pop();
        }
        Some(activity::Detail {
            item,
            command: tool_card::command(&tool.input).unwrap_or_default().to_owned(),
            shell: tool.shell.clone(),
            took: tool.took,
            output: tool.output.clone(),
            output_file: tool.background.as_ref().and_then(|b| b.output_file.clone()),
            ended: tool
                .background
                .as_ref()
                .and_then(|b| b.ended.as_ref().map(|(_, line)| line.clone()))
                .or_else(|| sub.and_then(|s| s.finished.as_deref().map(capitalize))),
            agent_type: sub.and_then(|s| s.agent_type.clone()).or_else(|| text("subagent_type")),
            prompt: text("prompt"),
            now: sub.and_then(|s| s.now.clone()).filter(|_| tool.status == ToolStatus::Running),
            log,
            report,
        })
    }

    /// Show tool call `id` in a dialog, with the thread's others of its sort a step away (←
    /// and →): background shells and subagents together, ordinary commands together.
    pub fn open_activity(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<activity::ActivityViewer>> {
        let detail = self.activity_detail(id)?;
        let ids = self.activity(detail.item.kind.is_task()).into_iter().map(|item| item.id).collect();
        let thread = cx.entity();
        let viewer = cx.new(|cx| activity::ActivityViewer::new(thread, id, ids, Some(detail), cx));
        let shown = viewer.clone();
        window.open_dialog(cx, move |dialog, window, cx| activity::dialog(dialog, &shown, window, cx));
        viewer.update(cx, |v, cx| v.focus(window, cx));
        Some(viewer)
    }

    /// Open what's running in the background (the newest, if several), or else the newest
    /// background shell or subagent. Says so when there's none.
    pub fn open_latest_activity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.activity(true);
        let latest = items.iter().rev().find(|item| item.state == activity::State::Running).or(items.last());
        match latest.map(|item| item.id.clone()) {
            Some(id) => {
                self.open_activity(&id, window, cx);
            }
            None => window.push_notification("Nothing has run in the background in this thread.", cx),
        }
    }

    /// The Markdown files Claude's replies in this thread link to, oldest first, each once.
    fn mentioned_markdown(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = Vec::new();
        for row in &self.rows {
            if let Row::Assistant(row) = row {
                for file in md_link::linked_files(&row.linked, &row.root) {
                    files.retain(|f| *f != file);
                    files.push(file);
                }
            }
        }
        files
    }

    /// Show a Markdown file in a dialog, rendered, with the thread's other mentioned files
    /// a step away (← and →).
    fn open_markdown(&mut self, file: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let mut files = self.mentioned_markdown();
        let ix = match files.iter().position(|f| *f == file) {
            Some(ix) => ix,
            None => {
                files.push(file);
                files.len() - 1
            }
        };
        let root = self.project_dir();
        let viewer = cx.new(|cx| md_link::MarkdownViewer::new(files, ix, root, cx));
        let shown = viewer.clone();
        window.open_dialog(cx, move |dialog, window, cx| md_link::dialog(dialog, &shown, window, cx));
        viewer.update(cx, |v, cx| v.focus(window, cx));
    }

    /// Open the Markdown file Claude mentioned last. Says so when it hasn't mentioned one.
    pub fn open_latest_markdown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.mentioned_markdown().pop() {
            Some(file) => self.open_markdown(file, window, cx),
            None => window.push_notification("Claude hasn't mentioned a Markdown file in this thread.", cx),
        }
    }

    fn fold_tool(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(Row::Tool(tool)) = self.rows.get_mut(ix) {
            tool.expanded = !tool.expanded;
        }
        self.remeasure(ix, cx);
    }

    /// Put the keyboard on the tool card before or after the one it's on, or else on the last.
    fn step_card(&mut self, back: bool, cx: &mut Context<Self>) {
        let cards: Vec<usize> = (0..self.rows.len()).filter(|ix| matches!(self.rows[*ix], Row::Tool(_))).collect();
        let Some(last) = cards.len().checked_sub(1) else { return };
        let at = self.picked_row().and_then(|ix| cards.iter().position(|card| *card == ix));
        let to = match at {
            Some(at) if back => at.saturating_sub(1),
            Some(at) => (at + 1).min(last),
            None => last,
        };
        self.leave_card(cx);
        let ix = cards[to];
        if let Row::Tool(tool) = &self.rows[ix] {
            self.picked_card = Some(tool.id.clone());
        }
        self.message_pin = None;
        self.remeasure(ix, cx);
        self.scroller.update(cx, |s, cx| s.scroll_to_item(ix, cx));
    }

    fn picked_row(&self) -> Option<usize> {
        self.tool_row(self.picked_card.as_ref()?)
    }

    fn leave_card(&mut self, cx: &mut Context<Self>) {
        let ix = self.picked_row();
        self.picked_card = None;
        if let Some(ix) = ix {
            self.remeasure(ix, cx);
        }
    }

    /// Scroll inside the picked card. `false` when all of it shows.
    fn scroll_card(&mut self, up: bool, cx: &mut Context<Self>) -> bool {
        let Some(Row::Tool(tool)) = self.picked_row().map(|ix| &self.rows[ix]) else { return false };
        let (scroll, most) = (&tool.scroll, tool.scroll.max_offset().y);
        if !tool.expanded || most <= px(0.) {
            return false;
        }
        let (page, mut offset) = (scroll.bounds().size.height * 0.8, scroll.offset());
        offset.y = (offset.y + if up { page } else { -page }).clamp(-most, px(0.));
        scroll.set_offset(offset);
        cx.notify();
        true
    }

    /// What the picked card's keys do, under it.
    fn card_hint(&self, tool: &ToolRow) -> String {
        let mut keys = vec![if tool.expanded { "Enter folds" } else { "Enter opens" }];
        if activity_item(tool).is_some() {
            keys.push("Ctrl+Enter shows all of it");
        }
        keys.extend(["Alt+Enter adds it to the prompt", "Alt+PageUp/PageDown another card", "Esc leaves"]);
        keys.join(" · ")
    }

    /// Open one of the menus under the prompt box, as a click on its button does.
    pub fn open_menu(&self, menu: ComposerMenu, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_kit::base::actions::Confirm;
        let button = self.menu_buttons[menu as usize].clone();
        let press = move |window: &mut Window, cx: &mut App| {
            button.dispatch_action(&Confirm { secondary: false }, window, cx);
        };
        // The thread may only just have been brought to the front, its buttons not drawn yet.
        if window.is_action_available_in(&Confirm { secondary: false }, &self.menu_buttons[menu as usize]) {
            window.defer(cx, press);
        } else {
            window.on_next_frame(press);
            window.refresh();
        }
    }

    fn tool_row(&self, tool_use_id: &str) -> Option<usize> {
        self.rows.iter().rposition(|r| matches!(r, Row::Tool(t) if t.id == tool_use_id))
    }

    /// The Agent (or Task) call `tool_use_id`, which started a subagent. Claude Code reports a
    /// long Bash command as a task too, with the same events and its description as the
    /// "report"; those are left out, so the card keeps its command and output.
    fn subagent_row(&self, tool_use_id: &str) -> Option<usize> {
        self.tool_row(tool_use_id)
            .filter(|&ix| matches!(&self.rows[ix], Row::Tool(t) if matches!(t.name.as_str(), "Agent" | "Task")))
    }

    /// Update the subagent started by tool call `tool_use_id` (creating it if events arrive
    /// before its start was seen).
    fn with_subagent(&mut self, tool_use_id: &str, cx: &mut Context<Self>, update: impl FnOnce(&mut Subagent)) {
        let Some(ix) = self.subagent_row(tool_use_id) else { return };
        if let Row::Tool(tool) = &mut self.rows[ix] {
            let sub = tool.subagent.get_or_insert_with(Subagent::default);
            update(sub);
            if sub.log.len() > SUBAGENT_LOG_LINES {
                let extra = sub.log.len() - SUBAGENT_LOG_LINES;
                sub.log.drain(..extra);
            }
        }
        self.remeasure(ix, cx);
    }

    /// Send the question card's answers, if every question has one.
    pub fn submit_answers(&mut self, ix: usize, cx: &mut Context<Self>) {
        let answers = match self.rows.get(ix) {
            Some(Row::Approval(ApprovalRow { kind: ApprovalKind::Question(card), .. })) => card.answers(cx),
            _ => None,
        };
        if let Some(answers) = answers {
            self.decide(ix, Decision::Answer { answers }, cx);
        }
    }

    pub fn side_questions(&self) -> &[SideQuestion] {
        &self.side_questions
    }

    /// Ask the agent something that doesn't join the conversation. A failure shows as the answer.
    pub fn ask_on_the_side(&mut self, question: &str, cx: &mut Context<Self>) {
        let asked = crate::side_question::with_earlier(question, &self.side_questions);
        let sent = if self.agent_kind != AgentKind::Claude {
            Err(anyhow::anyhow!("Side questions work with Claude only."))
        } else if self.session_id.is_none() {
            // Nothing to ask about yet, or the conversation still has to be handed to a new session.
            Err(anyhow::anyhow!("Send a message first. Side questions are about the current session."))
        } else {
            self.ensure_agent(cx).and_then(|agent| agent.ask_on_the_side(&asked))
        };
        let (id, answer) = match sent {
            Ok(id) => (id, None),
            Err(err) => (String::new(), Some(Err(format!("{err:#}")))),
        };
        self.last_active = std::time::Instant::now();
        let text = cx.new(|cx| TextViewState::markdown("", cx).selectable(true));
        self.side_questions.push(SideQuestion { id, question: question.to_string(), answer, text });
        let extra = self.side_questions.len().saturating_sub(SIDE_QUESTIONS_KEPT);
        self.side_questions.drain(..extra);
        cx.notify();
    }

    fn side_answered(&mut self, id: &str, answer: Result<String, String>, cx: &mut Context<Self>) {
        let Some(asked) = self.side_questions.iter_mut().find(|q| q.id == id && q.answer.is_none()) else { return };
        if let Ok(text) = &answer {
            asked.text.update(cx, |state, cx| state.set_text(text, cx));
        }
        asked.answer = Some(answer);
        cx.notify();
    }

    fn ensure_agent(&mut self, cx: &mut Context<Self>) -> anyhow::Result<&dyn AgentSession> {
        if self.agent.as_ref().is_some_and(|agent| agent.account_moved()) {
            self.agent = None;
            self._pump = None;
        }
        if self.agent.is_none() {
            if let Some(reason) = self.live_block_reason(cx) {
                anyhow::bail!("{reason}");
            }
            let (agent, events): (Box<dyn AgentSession>, _) = match self.backend.as_mut() {
                Some(Backend::Claude(options)) => {
                    options.resume = self.session_id.clone();
                    options.resume_at = self.resume_at.clone();
                    let (session, events) = ClaudeSession::spawn(options)?;
                    let _ = session.request_usage();
                    (Box::new(session), events)
                }
                Some(Backend::Acp(options)) => {
                    options.resume = self.session_id.clone();
                    let (session, events) = AcpSession::spawn(options)?;
                    let _ = session.request_usage();
                    (Box::new(session), events)
                }
                Some(Backend::Scripted(events)) => {
                    let (agent, rx) = ScriptedAgent::start(std::mem::take(events));
                    self.scripted_log = Some(agent.log.clone());
                    (Box::new(agent), rx)
                }
                None => anyhow::bail!("no agent backend"),
            };
            self._pump = Some(cx.spawn(async move |this, cx| pump_events(this, events, cx).await));
            self.agent = Some(agent);
        }
        Ok(self.agent.as_deref().expect("agent was just set"))
    }

    /// A fingerprint of everything [`crate::agent_slot::AgentSlot::status_column`] reads from this
    /// thread (overview, running background activity, touched files, model/account/usage metrics).
    /// Text-only streaming deltas leave this unchanged so they don't cascade full-window redraws.
    pub fn status_signature(&self) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.overview_now().hash(&mut h);
        self.overview_is_live().hash(&mut h);
        (self.latest_prompt_mark != 0).hash(&mut h);
        self.overview.goal.hash(&mut h);
        self.overview.next.hash(&mut h);
        self.overview.tasks.len().hash(&mut h);
        for task in &self.overview.tasks {
            task.done.hash(&mut h);
            task.text.hash(&mut h);
        }
        self.overview_busy.hash(&mut h);
        std::mem::discriminant(&self.agent_kind).hash(&mut h);
        self.account_id.hash(&mut h);
        self.account_name.hash(&mut h);
        self.context_window.hash(&mut h);
        self.model_name().hash(&mut h);
        self.context_tokens.hash(&mut h);
        self.cost().to_bits().hash(&mut h);
        self.cost_estimate.to_bits().hash(&mut h);
        // Order-independent hash of touched paths.
        self.touched.len().hash(&mut h);
        let mut touched_xor = 0u64;
        for path in &self.touched {
            let mut ph = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut ph);
            touched_xor ^= ph.finish();
        }
        touched_xor.hash(&mut h);
        for item in self.activity(true) {
            if item.state == activity::State::Running {
                item.id.hash(&mut h);
                std::mem::discriminant(&item.kind).hash(&mut h);
                item.title.hash(&mut h);
                item.note.hash(&mut h);
            }
        }
        h.finish()
    }

    /// Note work the process keeps doing after its turn ends.
    fn track_background(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::ToolStarted { id, name, input } => {
                if is_background(name, input) {
                    self.background.insert(id.clone());
                }
            }
            AgentEvent::ToolFinished { id, is_error: true, .. } => {
                self.background.remove(id);
            }
            // A background subagent reports when it's done; a background shell doesn't, so its
            // process stays until TJ quits.
            AgentEvent::SubagentFinished { tool_use_id, .. } => {
                self.background.remove(tool_use_id);
            }
            AgentEvent::Exited { .. } => self.background.clear(),
            _ => {}
        }
    }

    /// Background shells end with the process that ran them; one that never reported back is
    /// marked as no longer running.
    fn end_orphaned_shells(&mut self) {
        for row in &mut self.rows {
            if let Row::Tool(ToolRow { background: Some(background), .. }) = row
                && background.ended.is_none()
            {
                background.ended = Some((activity::State::Gone, "No longer running: its Claude process ended.".into()));
            }
        }
    }

    /// How long the Claude process has had nothing to do, when stopping it now loses nothing:
    /// the turn is over, nothing waits on the user or runs in the background. `None` when there
    /// is no process to stop.
    pub fn idle_for(&self) -> Option<std::time::Duration> {
        let stoppable = self.agent.is_some()
            && matches!(self.backend, Some(Backend::Claude(_) | Backend::Acp(_)))
            && self.status == Status::Idle
            && self.background.is_empty()
            && self.queued.is_none()
            && self.waiting.is_empty()
            && self.side_questions.iter().all(|q| q.answer.is_some())
            && self.summarizing.is_none()
            && !self.has_pending_approval();
        stoppable.then(|| self.last_active.elapsed())
    }

    /// Whether a shell or subagent it started is still going.
    pub fn runs_in_background(&self) -> bool {
        !self.background.is_empty()
    }

    /// Whether closing the thread now would cut something off: a turn, a question to the user, a
    /// background shell or a message on its way.
    pub fn is_busy(&self) -> bool {
        self.status != Status::Idle
            || !self.background.is_empty()
            || self.queued.is_some()
            || !self.waiting.is_empty()
            || self.has_pending_approval()
    }

    /// Stop the idle Claude process to free its memory. The conversation stays on screen, and
    /// the next message resumes the session in a new process with the thread's current model,
    /// effort, mode and account.
    pub fn stop_idle_process(&mut self) {
        if self.idle_for().is_none() {
            return;
        }
        // Dropping the session kills the process; with the pump gone its exit isn't reported.
        self.agent = None;
        self._pump = None;
        self.current_text = None;
    }

    /// Ask the thread's running agent process for a fresh usage snapshot, if one is live.
    pub fn request_live_usage(&self) -> bool {
        self.agent.as_ref().is_some_and(|agent| agent.request_usage().is_ok())
    }

    pub fn has_agent(&self) -> bool {
        self.agent.is_some()
    }

    #[cfg(test)]
    /// Use a scripted agent that is already running (tests).
    pub fn attach_scripted(&mut self, agent: ScriptedAgent) {
        self.scripted_log = Some(agent.log.clone());
        self.agent = Some(Box::new(agent));
    }

    // ---------- events ----------

    pub fn handle(&mut self, mut event: AgentEvent, cx: &mut Context<Self>) {
        // Keep transient updates out of the transcript and helper delta. ACP may
        // wrap MCP arguments, while Claude supplies the arguments directly.
        match &event {
            AgentEvent::ToolStarted { id, name, input } | AgentEvent::ToolUpdated { id, name, input }
                if is_overview_call(name, input) =>
            {
                self.overview_calls.insert(id.clone());
                // Replay restores the overview from its saved record instead.
                if !self.replaying
                    && let Ok(overview) = overview::patch(&self.overview, input.get("arguments").unwrap_or(input))
                {
                    self.overview_by_agent = true;
                    // Text after the call starts a new line, past what the overview has read.
                    self.plain_current = None;
                    if overview != self.overview || self.overview_mark < self.latest_prompt_mark {
                        self.apply_overview(overview, self.plain.len(), cx);
                    }
                }
                return;
            }
            AgentEvent::ToolFinished { id, .. } if self.overview_calls.remove(id) => return,
            AgentEvent::SideAnswer { id, answer } => {
                self.side_answered(id, answer.clone(), cx);
                return;
            }
            AgentEvent::Exited { .. } => {
                for asked in self.side_questions.iter_mut().filter(|q| q.answer.is_none()) {
                    asked.answer = Some(Err("Claude stopped before it answered.".into()));
                }
            }
            _ => {}
        }
        if let AgentEvent::PermissionRequested(request) = &event
            && !self.replaying
            && self.mode == PermissionMode::FullAccess
            && !request.asks_the_user()
            && let Some(agent) = &self.agent
        {
            // Full access is the same with every agent: whatever it still asks is approved here.
            match agent.respond(request, Decision::Approve) {
                Ok(()) => return,
                Err(err) => self.notice(NoticeKind::Error, format!("Could not approve: {err:#}"), cx),
            }
        }
        if let AgentEvent::ToolFinished { images, .. } = &mut event {
            self.save_tool_images(images);
        }
        // A call's time is measured here and saved with it, so a reopened thread shows it too.
        if let AgentEvent::ToolFinished { id, took_ms, .. } = &mut event
            && took_ms.is_none()
        {
            let started = self.tool_row(id).and_then(|ix| match &self.rows[ix] {
                Row::Tool(tool) => tool.started,
                _ => None,
            });
            *took_ms = started.map(|at| at.elapsed().as_millis() as u64);
        }
        match &event {
            // Process lifecycle and live usage aren't part of the conversation.
            AgentEvent::Started { .. }
            | AgentEvent::TurnStarted
            | AgentEvent::Exited { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::Plan(_)
            | AgentEvent::Models(_)
            | AgentEvent::MessageId(_)
            | AgentEvent::Modes(_) => {}
            // The prompt is saved when it's taken in, where it falls in the conversation.
            AgentEvent::MessageTaken { .. } | AgentEvent::MessageDropped { .. } => {}
            AgentEvent::TextDelta(text) if !self.replaying => self.pending_text.push_str(text),
            _ => self.write(Record::Event { event: event.clone() }),
        }
        if !self.replaying {
            // Quota refreshes are independent of the work in this thread.
            if !matches!(event, AgentEvent::Usage { .. }) {
                self.last_active = std::time::Instant::now();
            }
            self.track_background(&event);
        }
        let had_agent = self.has_agent();
        let status_before = self.status;
        let session_before = self.session_id.clone();
        // A finished tool may have changed files; the workspace refreshes the project's changes.
        let tool_finished = matches!(event, AgentEvent::ToolFinished { .. });
        // The workspace saves a new title and keeps a listed model menu for new threads.
        let described = matches!(event, AgentEvent::Title(_) | AgentEvent::Models(_));
        self.handle_event(event, cx);
        if !self.replaying
            && (tool_finished
                || described
                || self.has_agent() != had_agent
                || self.status != status_before
                || self.session_id != session_before)
        {
            cx.emit(ThreadChanged);
        }
    }

    fn handle_event(&mut self, event: AgentEvent, cx: &mut Context<Self>) {
        // Claude can start a turn on its own (to report a background subagent's result).
        if !self.replaying
            && self.status == Status::Idle
            && matches!(event, AgentEvent::TextStarted | AgentEvent::TextDelta(_) | AgentEvent::ToolStarted { .. })
        {
            self.begin_turn(cx);
            self.status = Status::Running;
        }
        match event {
            AgentEvent::TurnStarted => {
                if !self.replaying && self.status == Status::Idle {
                    self.begin_turn(cx);
                    self.status = Status::Running;
                }
            }
            AgentEvent::Started { version, permission_mode, commands } => {
                if !commands.is_empty() {
                    self.session_commands = commands;
                }
                let (binary, tested) = match self.agent_kind {
                    AgentKind::Antigravity => ("agy", crate::agent::acp::TESTED_VERSION),
                    _ => ("claude", claude::TESTED_VERSION),
                };
                if let Some(version) = version.filter(|v| {
                    self.agent_kind != AgentKind::Codex && !self.version_warned && claude::is_newer(v, tested)
                }) {
                    self.version_warned = true;
                    self.notice(
                        NoticeKind::Warning,
                        format!(
                            "{binary} {version} is newer than the version TJ was tested with ({tested}). If something looks wrong, that's the likely cause."
                        ),
                        cx,
                    );
                }
                if let Some(mode) = permission_mode {
                    self.mode = mode;
                }
            }
            AgentEvent::MessageId(id) => self.last_message = Some(id),
            AgentEvent::SessionInfo { session_id, model } => {
                if self.session_id.as_ref() != Some(&session_id) {
                    // It went on in a session of its own, which now starts where it was taken to.
                    self.resume_at = None;
                }
                self.session_id = Some(session_id);
                self.model = model.or(self.model.take());
            }
            AgentEvent::Models(models) => self.listed_models = Some(models),
            AgentEvent::Modes(modes) => self.listed_modes = Some(modes),
            AgentEvent::Title(title) => {
                if !self.named {
                    self.title = Some(title);
                }
            }
            AgentEvent::SubagentStarted { tool_use_id, description, agent_type } => {
                if let Some(ix) = self.subagent_row(&tool_use_id) {
                    if let Row::Tool(tool) = &mut self.rows[ix] {
                        tool.status = ToolStatus::Running;
                        if !description.is_empty() {
                            tool.summary = description;
                        }
                        // Claude can launch asynchronously without run_in_background in the input.
                        if !self.replaying {
                            self.background.insert(tool_use_id.clone());
                        }
                        tool.subagent = Some(Subagent { agent_type, ..Default::default() });
                    }
                    self.remeasure(ix, cx);
                }
            }
            AgentEvent::SubagentProgress { tool_use_id, description, tool_uses, tokens } => {
                self.with_subagent(&tool_use_id, cx, |sub| {
                    if !description.is_empty() {
                        sub.now = Some(description);
                    }
                    sub.tool_uses = tool_uses.or(sub.tool_uses);
                    sub.tokens = tokens.or(sub.tokens);
                });
            }
            AgentEvent::SubagentTool { tool_use_id, name, input } => {
                if !self.replaying
                    && let Some(path) = edited_file(&name, &input)
                {
                    // How a subagent's own calls end isn't reported, so this counts as edited.
                    cx.emit(ThreadEdited { call: tool_use_id.clone(), path: path.to_string(), done: true });
                }
                let line = format!("{name}: {}", truncate(&tool_summary(&name, &input), 200));
                self.with_subagent(&tool_use_id, cx, |sub| {
                    sub.now = Some(line.clone());
                    sub.log.push(line);
                });
            }
            AgentEvent::SubagentText { tool_use_id, text } => {
                self.with_subagent(&tool_use_id, cx, |sub| sub.log.push(truncate(text.trim(), 600)));
            }
            AgentEvent::SubagentFinished { tool_use_id, status, summary, output_file } => {
                self.subagent_finished(tool_use_id, status, summary, output_file, cx)
            }
            AgentEvent::CommandOutput { command, text } => {
                self.current_text = None;
                if !text.trim().is_empty() {
                    self.push_text_row(false, &text, cx);
                    let what = if command.is_empty() { "A slash command".to_string() } else { format!("/{command}") };
                    // A review's findings are the next agent's work, so they're kept whole.
                    self.plain.push(format!("({what} printed: {})", truncate(text.trim(), 4000)));
                    self.plain_current = None;
                }
            }
            AgentEvent::ConversationReset => {
                self.current_text = None;
                self.context_tokens = None;
                // What came before isn't in the session it goes on in.
                self.resume_at = None;
                self.last_message = None;
                self.plain.push("(The user cleared Claude's context; it starts again from here.)".into());
                self.plain_current = None;
                self.notice(
                    NoticeKind::Info,
                    "Context cleared. Claude starts a new conversation from here; the messages above are only kept for you.",
                    cx,
                );
            }
            AgentEvent::Compacted { pre_tokens, manual } => {
                self.current_text = None;
                self.context_tokens = None;
                let how = if manual {
                    "Conversation compacted"
                } else {
                    "Context was full, so the conversation was compacted"
                };
                let from = pre_tokens.map(|t| format!(" (from {}k tokens)", t.div_ceil(1000))).unwrap_or_default();
                self.notice(NoticeKind::Info, format!("{how}{from}. Claude carries on from a summary."), cx);
            }
            AgentEvent::TextStarted => {
                self.current_text = Some(self.push_text_row(false, "", cx));
                self.plain.push("Claude: ".into());
                self.plain_current = Some(self.plain.len() - 1);
            }
            AgentEvent::TextDelta(text) => self.text_delta(text, cx),
            AgentEvent::ToolStarted { id, name, input } => self.tool_started(id, name, input, cx),
            AgentEvent::ToolUpdated { id, name, input } => {
                if let Some(ix) = self.tool_row(&id)
                    && let Row::Tool(tool) = &mut self.rows[ix]
                {
                    tool.summary = tool_summary(&name, &input);
                    tool.name = name;
                    tool.input = input;
                    self.remeasure(ix, cx);
                }
            }
            AgentEvent::ToolFinished { id, output, is_error, images, took_ms } => {
                self.tool_finished(id, output, is_error, images, took_ms, cx)
            }
            AgentEvent::PermissionRequested(request) => self.permission_requested(request, cx),
            AgentEvent::PermissionWithdrawn { id } => {
                if let Some(ix) = self.rows.iter().position(|r| matches!(r, Row::Approval(a) if a.request.id == id)) {
                    if let Row::Approval(row) = &mut self.rows[ix]
                        && row.outcome.is_none()
                    {
                        row.outcome = Some("No longer needed".into());
                    }
                    self.remeasure(ix, cx);
                }
            }
            AgentEvent::ModelInUse(model) => self.model = Some(model),
            AgentEvent::Context { tokens, window } => {
                self.context_tokens = tokens.or(self.context_tokens);
                self.context_window = window.or(self.context_window);
                // An old transcript's window may be out of date; only a live one is kept.
                if let (false, Some(window), Some(model)) = (self.replaying, window, self.model_name()) {
                    crate::usage::Usage::set_context_window(cx, model, window);
                }
            }
            AgentEvent::Usage { windows, complete } => {
                if !self.replaying {
                    let key = self.usage_key();
                    let now = chrono::Utc::now().timestamp();
                    crate::usage::Usage::update(cx, &key, |u| {
                        if complete {
                            u.replace(windows);
                        } else {
                            u.merge(windows);
                        }
                        u.updated_at = Some(now);
                    });
                    crate::usage::Usage::finish_refresh(cx, &key);
                }
            }
            AgentEvent::Plan(plan) => {
                if !self.replaying {
                    let key = self.usage_key();
                    crate::usage::Usage::update(cx, &key, |u| u.plan = Some(plan));
                    crate::usage::Usage::finish_refresh(cx, &key);
                }
            }
            AgentEvent::CostEstimate(dollars) => self.cost_estimate += dollars,
            AgentEvent::TurnFinished { cost_usd, process_total_usd, duration_ms, is_error, error } => {
                self.turn_finished(cost_usd, process_total_usd, duration_ms, is_error, error, cx)
            }
            AgentEvent::MessageTaken { id } => {
                if let Some(ix) = self.waiting.iter().position(|w| w.id == id) {
                    let message = self.waiting.remove(ix);
                    // Taken in without stopping the turn: its end is a real one again.
                    if message.sending_now && self.status != Status::Idle {
                        self.making_way = false;
                    }
                    self.take_in(&message.text, &message.attachments, cx);
                    // Send now can end the turn before this message starts the next.
                    self.status = Status::Running;
                }
            }
            AgentEvent::MessageDropped { id } => {
                if let Some(ix) = self.waiting.iter().position(|w| w.id == id) {
                    let message = self.waiting.remove(ix);
                    if !message.withdrawing {
                        let agent = self.agent_kind.label();
                        self.notice(
                            NoticeKind::Warning,
                            format!("{agent} didn't take a message in. It's back in the prompt box."),
                            cx,
                        );
                    }
                    self.give_back(message);
                    cx.notify();
                }
            }
            AgentEvent::Error(message) => self.notice(NoticeKind::Error, message, cx),
            // Taken in `handle`, before anything is saved.
            AgentEvent::SideAnswer { .. } => {}
            AgentEvent::Exited { code, stderr } => self.exited(code, stderr, cx),
        }
        cx.notify();
    }

    /// The process ended. Sending another message starts a new one.
    fn exited(&mut self, code: Option<i32>, stderr: String, cx: &mut Context<Self>) {
        self.cut_turn_short(cx);
        // It never got to the message it was to go back to: start over, told of the conversation.
        let lost = self.resume_at.is_some()
            && !self.replaying
            && ["No message found", "No conversation found"].iter().any(|why| stderr.contains(why));
        if lost {
            self.start_over();
        }
        self.agent = None;
        self._pump = None;
        crate::usage::Usage::finish_refresh(cx, &self.usage_key());
        self.end_orphaned_shells();
        self.retire_approvals();
        self.current_text = None;
        // The turn it was on won't report its cost now; keep what it was estimated at.
        self.cost_usd += std::mem::take(&mut self.cost_estimate);
        if self.status != Status::Idle || code.is_some_and(|c| c != 0) {
            let detail = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").to_string();
            let code = code.map_or("a signal".to_string(), |c| format!("code {c}"));
            if !std::mem::take(&mut self.interrupted) && !self.replaying {
                let why = format!("{}'s process exited ({code}). {detail}", self.agent_kind.label());
                cx.emit(ThreadNeedsYou { kind: AttentionKind::Stopped, detail: one_line(&why, NEEDS_YOU_DETAIL) });
            }
            self.notice(
                NoticeKind::Error,
                format!(
                    "{} stopped ({code}). {detail} {}",
                    self.agent_kind.label(),
                    if lost {
                        "Sending the message again starts a new session, with this conversation as context."
                    } else {
                        "Sending another message resumes the conversation."
                    }
                ),
                cx,
            );
        }
        self.status = Status::Idle;
        self.making_way = false;
        // Messages it hadn't read yet went with it; they're kept for sending again.
        for message in std::mem::take(&mut self.waiting) {
            self.give_back(message);
        }
    }

    /// The agent's session can't be continued: the next message starts a new one, with the
    /// conversation as context.
    fn start_over(&mut self) {
        self.session_id = None;
        self.resume_at = None;
        self.last_message = None;
        self.handoff_from = Some(self.agent_kind);
        let transcript = self.files_dir.as_ref().map(|dir| dir.with_extension("jsonl"));
        self.handoff =
            Some(crate::handoff::agent_context(&self.plain, &self.overview, &self.touched, transcript.as_deref()));
    }

    /// The turn is over: settle its cost, say what needs saying, and go on to waiting messages.
    fn turn_finished(
        &mut self,
        cost_usd: Option<f64>,
        process_total_usd: Option<f64>,
        duration_ms: Option<u64>,
        is_error: bool,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        // Older transcripts kept the process's running total; a smaller one is a new
        // process, counting from zero again.
        let cost_usd = cost_usd.or_else(|| {
            let total = process_total_usd?;
            let turn = if total >= self.legacy_total { total - self.legacy_total } else { total };
            self.legacy_total = total;
            Some(turn)
        });
        self.end_turn(cx);
        self.current_text = None;
        self.status = Status::Idle;
        self.overview_calls.clear();
        // An agent that closed the turn with its own update (now cleared) needs no helper.
        if !(std::mem::take(&mut self.overview_by_agent) && self.overview.now.is_none()) {
            self.update_overview(cx);
        }
        // Spending limits only come from get_usage, so ask again after each turn.
        if let (false, Some(agent)) = (self.replaying, &self.agent) {
            let _ = agent.request_usage();
        }
        // Claude Code's figure replaces the running estimate. A turn without one (a slash
        // command) leaves it waiting: a background subagent may still be running up cost.
        if let Some(cost) = cost_usd {
            self.cost_usd += cost;
            self.cost_estimate = 0.0;
        }
        // A turn the user stopped themselves needs no telling, nor one that made way for a
        // message sent now; one with messages still to answer isn't finished.
        let stopped = std::mem::take(&mut self.interrupted);
        if !self.replaying && !is_error && !stopped && !self.making_way && self.handoff_from.take().is_some() {
            self.handoff = None;
            cx.emit(ThreadChanged);
        }
        let made_way = std::mem::take(&mut self.making_way);
        if !self.replaying && !stopped && !made_way {
            let (kind, detail) = match (is_error, &error) {
                (true, Some(error)) => (AttentionKind::Stopped, format!("The turn failed: {error}")),
                (true, None) => (AttentionKind::Stopped, "The turn failed.".into()),
                (false, _) => (AttentionKind::Finished, self.last_reply().unwrap_or_default()),
            };
            if kind != AttentionKind::Finished || self.waiting.is_empty() {
                cx.emit(ThreadNeedsYou { kind, detail: one_line(&detail, NEEDS_YOU_DETAIL) });
            }
        }
        if is_error && !made_way {
            self.notice(NoticeKind::Error, error.unwrap_or_else(|| "The turn failed.".into()), cx);
        }
        let mut parts = Vec::new();
        // A local slash command's turn has no cost or time; a footer would only name the model.
        if let Some(model) = self.model.as_ref().filter(|_| cost_usd.is_some() || duration_ms.is_some()) {
            parts.push(short_model(model));
        }
        if let Some(cost) = cost_usd {
            parts.push(format!("${cost:.4}"));
        }
        if let Some(ms) = duration_ms {
            parts.push(format!("{:.1}s", ms as f64 / 1000.0));
        }
        if !parts.is_empty() {
            self.push_row(Row::Footer(parts.join(" · ").into()), cx);
        }
        self.release_waiting(cx);
    }

    /// The agent asks for approval, or has a question or a plan.
    fn permission_requested(&mut self, request: crate::agent::PermissionRequest, cx: &mut Context<Self>) {
        self.current_text = None;
        let kind = match request.tool_name.as_str() {
            "AskUserQuestion" => QuestionCard::parse(&request.input, cx)
                .map(|card| ApprovalKind::Question(Box::new(card)))
                .unwrap_or(ApprovalKind::Tool),
            "ExitPlanMode" => match request.input.get("plan").and_then(Value::as_str) {
                Some(plan) => {
                    self.plain.push(format!("(Claude proposed a plan:\n{})", truncate(plan, 1500)));
                    let plan = plan.to_string();
                    ApprovalKind::Plan(cx.new(|cx| TextViewState::markdown(&plan, cx).selectable(true)))
                }
                None => ApprovalKind::Tool,
            },
            crate::agent::ELICITATION_TOOL => {
                ApprovalKind::Elicitation(Box::new(ElicitationCard::parse(&request.input)))
            }
            _ => ApprovalKind::Tool,
        };
        if !self.replaying {
            let needs_you = self.approval_needs_you(&request, &kind);
            cx.emit(needs_you);
        }
        self.push_row(Row::Approval(ApprovalRow { request, kind, outcome: None, feedback: None }), cx);
        self.status = Status::AwaitingApproval;
    }

    /// A tool call ended: complete its card.
    fn tool_finished(
        &mut self,
        id: String,
        output: String,
        is_error: bool,
        images: Vec<crate::agent::ToolImage>,
        took_ms: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let images: Vec<_> = images.iter().filter_map(|image| self.tool_image(image)).collect();
        if let Some(ix) = self.rows.iter().rposition(|r| matches!(r, Row::Tool(t) if t.id == id)) {
            if let Row::Tool(tool) = &mut self.rows[ix] {
                // A picture is the point of reading one, so its card opens.
                if !images.is_empty() {
                    tool.expanded = true;
                    tool.images = images;
                }
                if let Some(background) = &mut tool.background {
                    if is_error {
                        background.ended = Some((activity::State::Failed, tool_card::first_line(&output)));
                    } else if let Some(file) = background_output_file(&output) {
                        background.output_file = Some(file);
                    }
                }
                // A background subagent's call returns at once ("Async agent launched");
                // the row stays working until the subagent itself finishes.
                if tool.subagent.as_ref().is_some_and(|s| s.finished.is_none()) && !is_error {
                    self.remeasure(ix, cx);
                    return;
                }
                tool.status = if is_error { ToolStatus::Failed } else { ToolStatus::Done };
                tool.took = took_ms.map(std::time::Duration::from_millis);
                if let Some(shell) = &mut tool.shell {
                    shell.finish(&output, is_error);
                }
                let command = tool_card::command(&tool.input).unwrap_or_default();
                if !self.replaying && !is_error && tool.name == "Bash" && crate::tracked::opens_pr(command) {
                    let urls = crate::tracked::pr_links(&output);
                    if !urls.is_empty() {
                        cx.emit(ThreadOpenedPrs { urls, folder: crate::tracked::command_folder(command) });
                    }
                }
                if !self.replaying
                    && !is_error
                    && let Some(path) = edited_file(&tool.name, &tool.input)
                {
                    cx.emit(ThreadEdited { call: id, path: path.to_string(), done: true });
                }
                if is_error {
                    self.plain.push(format!("({} failed: {})", tool.name, truncate(&output, 240)));
                    self.plain_current = None;
                }
                tool.output = Some(output);
            }
            self.remeasure(ix, cx);
        }
    }

    /// A tool call began: add its card.
    fn tool_started(&mut self, id: String, name: String, input: Value, cx: &mut Context<Self>) {
        self.current_text = None;
        // Questions and plans get their own cards; a tool row would only repeat them.
        if matches!(name.as_str(), "AskUserQuestion" | "ExitPlanMode") {
            return;
        }
        if let Some(path) = edited_file(&name, &input) {
            self.touched.insert(path.to_string());
            if !self.replaying {
                cx.emit(ThreadEdited { call: id.clone(), path: path.to_string(), done: false });
            }
        }
        let summary = tool_summary(&name, &input);
        let line = match (name.as_str(), input.get("todos").and_then(Value::as_array)) {
            // Claude's own task list is the best evidence for the overview's tasks.
            ("TodoWrite", Some(todos)) => {
                let items: Vec<String> = todos
                    .iter()
                    .filter_map(|t| {
                        let done = t.get("status").and_then(Value::as_str) == Some("completed");
                        Some(format!("[{}] {}", if done { "x" } else { " " }, t.get("content")?.as_str()?))
                    })
                    .collect();
                format!("(Claude updated its task list: {})", items.join("; "))
            }
            ("ReportFindings", _) => format!("(Claude reported code review findings: {summary})"),
            _ => format!("(Claude used {name}: {})", truncate(&summary, 300)),
        };
        self.plain.push(line);
        self.plain_current = None;
        let expanded = tool_card::opens_by_default(&name);
        let background = is_background(&name, &input).then(Background::default);
        let shell = tool_card::is_terminal(&name)
            .then(|| tool_card::ShellText::new(tool_card::command(&input).unwrap_or_default()));
        self.push_row(
            Row::Tool(ToolRow {
                id,
                name,
                input,
                images: Vec::new(),
                shell,
                scroll: ScrollHandle::new(),
                summary,
                status: ToolStatus::Running,
                output: None,
                expanded,
                started: (!self.replaying).then(std::time::Instant::now),
                took: None,
                subagent: None,
                background,
                shared: None,
            }),
            cx,
        );
    }

    /// Warn on an edit's card that another thread changed the file too.
    pub fn warn_shared(&mut self, call: &str, shared: SharedFile, cx: &mut Context<Self>) {
        if let Some(ix) = self.tool_row(call)
            && let Row::Tool(tool) = &mut self.rows[ix]
        {
            tool.shared = Some(shared);
            self.remeasure(ix, cx);
        }
    }

    #[cfg(test)]
    pub fn shared_file(&self, call: &str) -> Option<SharedFile> {
        self.rows.iter().find_map(|row| match row {
            Row::Tool(tool) if tool.id == call => tool.shared.clone(),
            _ => None,
        })
    }

    fn shared_warning(&self, ix: usize, shared: &SharedFile, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .id(SharedString::from(format!("shared-file-{ix}")))
            .test_support()
            .gap_2()
            .text_sm()
            .child(
                gpui_kit::component::Icon::new(gpui_kit::assets::IconName::TriangleAlert)
                    .xsmall()
                    .flex_none()
                    .text_color(cx.theme().warning),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(format!("{} also changed {}, which wasn't committed yet.", shared.with, shared.file)),
            )
            .when(shared.worktree, |el| {
                el.child(
                    Button::new(SharedString::from(format!("shared-worktree-{ix}")))
                        .ghost()
                        .xsmall()
                        .flex_none()
                        .label("New worktree…")
                        .tooltip(crate::keybindings::tooltip(
                            "Start a thread in its own folder, so edits can't mix",
                            "new_worktree",
                            cx,
                        ))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ThreadAction::NewWorktree))),
                )
            })
            .into_any_element()
    }

    /// A subagent or background shell ended.
    fn subagent_finished(
        &mut self,
        tool_use_id: String,
        status: String,
        summary: Option<String>,
        output_file: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.subagent_row(&tool_use_id)
            && let Row::Tool(tool) = &mut self.rows[ix]
        {
            tool.status = if status == "completed" { ToolStatus::Done } else { ToolStatus::Failed };
            let sub = tool.subagent.get_or_insert_with(Subagent::default);
            sub.now = None;
            sub.finished = Some(status.clone());
            sub.summary = summary.clone();
            // The report is what the overview writer most needs from a subagent.
            self.plain.push(format!(
                "(Subagent \"{}\" {status}: {})",
                tool.summary,
                truncate(summary.as_deref().unwrap_or(""), 800)
            ));
            self.plain_current = None;
            self.remeasure(ix, cx);
        } else if let Some(ix) = self.tool_row(&tool_use_id)
            && let Row::Tool(tool) = &mut self.rows[ix]
            && let Some(background) = &mut tool.background
        {
            // A background shell: how it exited, and where its output is.
            let state = if status == "completed" { activity::State::Done } else { activity::State::Failed };
            background.ended = Some((state, summary.unwrap_or_else(|| capitalize(&status))));
            if let Some(file) = output_file {
                background.output_file = Some(PathBuf::from(file));
            }
            cx.notify();
        }
    }

    /// More of the reply arrived.
    fn text_delta(&mut self, text: String, cx: &mut Context<Self>) {
        let ix = match self.current_text {
            Some(ix) => ix,
            None => {
                let ix = self.push_text_row(false, "", cx);
                self.current_text = Some(ix);
                ix
            }
        };
        let made = match self.rows.get_mut(ix) {
            Some(Row::Assistant(row)) => row.push_str(&text, cx),
            _ => false,
        };
        // A replayed card gets its time from the record saved after it.
        if made && !self.replaying {
            let at = chrono::Utc::now().timestamp();
            self.stamp_summary(at);
            self.write(Record::SummaryTime { at });
        }
        let plain = match self.plain_current {
            Some(plain) => plain,
            None => {
                self.plain.push("Claude: ".into());
                self.plain.len() - 1
            }
        };
        self.plain[plain].push_str(&text);
        self.plain_current = Some(plain);
        self.remeasure(ix, cx);
    }

    /// The turn is over. Claude Code goes on to the messages it holds by itself; for an agent
    /// that can't hold them, the oldest goes out now and the rest wait for its turn.
    fn release_waiting(&mut self, cx: &mut Context<Self>) {
        if self.replaying {
            return;
        }
        if self.waiting.iter().any(|w| w.handed && !w.withdrawing) {
            self.status = Status::Running;
            return;
        }
        let held = |w: &&Waiting| !w.handed;
        let Some(ix) = (self.waiting.iter().position(|w| held(&w) && w.sending_now))
            .or_else(|| self.waiting.iter().position(|w| held(&w)))
        else {
            return;
        };
        let message = self.waiting.remove(ix);
        self.take_in(&message.text, &message.attachments, cx);
        self.dispatch(&message.text, message.attachments.into_iter().map(|a| a.image).collect(), cx);
    }

    /// What a permission request asks of the user, for the notification.
    fn approval_needs_you(&self, request: &crate::agent::PermissionRequest, kind: &ApprovalKind) -> ThreadNeedsYou {
        let text = |key: &str| request.input.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        let (kind, detail) = match kind {
            ApprovalKind::Question(_) => {
                let questions = request.input.get("questions").and_then(Value::as_array);
                let first = questions
                    .and_then(|q| q.first())
                    .and_then(|q| q.get("question"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let more = questions.map_or(0, |q| q.len().saturating_sub(1));
                let detail = if more > 0 {
                    format!("{} (and {more} more)", one_line(first, NEEDS_YOU_DETAIL))
                } else {
                    first.into()
                };
                (AttentionKind::Question, detail)
            }
            // The plan's first line, usually its heading.
            ApprovalKind::Plan(_) => {
                let plan = text("plan");
                let first = plan.lines().map(|l| l.trim_start_matches('#').trim()).find(|l| !l.is_empty());
                (AttentionKind::Plan, first.unwrap_or_default().to_string())
            }
            ApprovalKind::Elicitation(card) => (AttentionKind::Input, card.summary()),
            ApprovalKind::Tool => {
                let summary = request.description.clone().filter(|d| !d.trim().is_empty()).unwrap_or_else(|| {
                    tool_card::header_summary(&request.tool_name, &request.input, "", &self.project_dir())
                });
                let title = tool_card::title(&request.tool_name);
                let detail = if summary.trim().is_empty() { title } else { format!("{title}: {summary}") };
                (AttentionKind::Approval, detail)
            }
        };
        ThreadNeedsYou { kind, detail: one_line(&detail, NEEDS_YOU_DETAIL) }
    }

    /// The text of Claude's last reply in this turn (none if it only used tools).
    fn last_reply(&self) -> Option<String> {
        self.plain
            .iter()
            .rev()
            .take_while(|line| !line.starts_with("User: "))
            .find_map(|line| line.strip_prefix("Claude: ").filter(|text| !text.trim().is_empty()))
            .map(str::to_owned)
    }

    fn has_pending_approval(&self) -> bool {
        self.rows.iter().any(|r| matches!(r, Row::Approval(a) if a.outcome.is_none()))
    }

    /// The pending tool permission card (or `plan`) the keyboard acts on: the one whose feedback
    /// field has focus, else the first still waiting.
    fn pending_card(&self, plan: bool, window: &Window, cx: &App) -> Option<usize> {
        let mut first = None;
        for (ix, row) in self.rows.iter().enumerate() {
            let Row::Approval(approval) = row else { continue };
            let fits = match approval.kind {
                ApprovalKind::Tool => !plan,
                ApprovalKind::Plan(_) => plan,
                _ => false,
            };
            if approval.outcome.is_some() || !fits {
                continue;
            }
            if approval.feedback.as_ref().is_some_and(|f| f.focus_handle(cx).is_focused(window)) {
                return Some(ix);
            }
            first.get_or_insert(ix);
        }
        first
    }

    /// Go to the waiting card's field for a reason, or for what to change in a plan. From there
    /// the card's keys still answer it.
    fn give_reason(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.pending_card(false, window, cx).or_else(|| self.pending_card(true, window, cx)) else {
            return;
        };
        self.ensure_feedback(ix, window, cx);
        if let Some(Row::Approval(ApprovalRow { feedback: Some(feedback), .. })) = self.rows.get(ix) {
            let field = feedback.focus_handle(cx);
            window.focus(&field, cx);
            self.scroller.update(cx, |s, cx| s.scroll_to_item(ix, cx));
        }
    }

    /// Answer the waiting tool permission card, or the waiting plan, from the keyboard, returning focus to the prompt
    /// box if the user was typing in the card's feedback field.
    fn answer_permission(&mut self, decision: Decision, window: &mut Window, cx: &mut Context<Self>) {
        if self.question_focus().is_some() {
            return;
        }
        let plan = matches!(decision, Decision::StartPlan { .. });
        self.answer_card(plan, decision, window, cx);
    }

    fn answer_card(&mut self, plan: bool, decision: Decision, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.pending_card(plan, window, cx) else {
            return;
        };
        // Its card has no such button.
        if decision == Decision::ApproveForSession
            && matches!(&self.rows[ix], Row::Approval(row) if row.request.no_standing_grant)
        {
            return;
        }
        let restore_prompt = match self.rows.get(ix) {
            Some(Row::Approval(row)) => row.feedback.as_ref().is_some_and(|f| f.focus_handle(cx).is_focused(window)),
            _ => false,
        };
        self.decide(ix, decision, cx);
        if restore_prompt {
            let prompt = self.prompt.focus_handle(cx);
            window.focus(&prompt, cx);
        }
    }

    // ---------- rows ----------

    fn push_row(&mut self, row: Row, cx: &mut Context<Self>) -> usize {
        self.rows.push(row);
        self.scroller.update(cx, |s, cx| {
            s.append(1, cx);
        });
        self.rows.len() - 1
    }

    /// Give the latest 80/20 summary card the time it was made.
    fn stamp_summary(&mut self, at: i64) {
        let card = self.rows.iter_mut().rev().find_map(|row| match row {
            Row::Assistant(AssistantRow { summary: Some((_, card)), .. }) => Some(card),
            _ => None,
        });
        if let Some(card) = card {
            card.set_at(at);
        }
    }

    fn push_text_row(&mut self, user: bool, text: &str, cx: &mut Context<Self>) -> usize {
        let row = if user {
            let body = cx.new(|cx| TextViewState::markdown(text, cx).selectable(true));
            Row::User(body, text.to_string().into(), Vec::new())
        } else {
            Row::Assistant(AssistantRow::new(text, self.project_dir(), cx))
        };
        self.push_row(row, cx)
    }

    fn notice(&mut self, kind: NoticeKind, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.push_row(Row::Notice(kind, text.into()), cx);
        cx.notify();
    }

    fn remeasure(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.scroller.update(cx, |s, cx| {
            s.remeasure_items(ix..ix + 1, cx);
        });
        cx.notify();
    }

    #[cfg(test)]
    pub fn approval_rows(&self) -> Vec<usize> {
        (0..self.rows.len()).filter(|ix| matches!(self.rows[*ix], Row::Approval(_))).collect()
    }

    #[cfg(test)]
    pub fn approval_outcome(&self, ix: usize) -> Option<String> {
        match self.rows.get(ix) {
            Some(Row::Approval(row)) => row.outcome.clone(),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn feedback_input(&self, ix: usize) -> Option<Entity<InputState>> {
        match self.rows.get(ix) {
            Some(Row::Approval(row)) => row.feedback.clone(),
            _ => None,
        }
    }

    // ---------- rendering ----------

    /// Make the field for a reason on a waiting card that takes one.
    fn ensure_feedback(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let agent = self.agent_kind.label();
        // ACP has no way to pass a reason with a refusal, so only Claude is asked for one.
        let takes_feedback = self.agent_kind == AgentKind::Claude;
        if let Some(Row::Approval(row)) = self.rows.get_mut(ix)
            && takes_feedback
            && row.outcome.is_none()
            && row.feedback.is_none()
            && !matches!(row.kind, ApprovalKind::Elicitation(_))
        {
            let hint = match row.kind {
                ApprovalKind::Plan(_) => "Optional: what should change in the plan? (Alt+R)".to_string(),
                _ => format!("Optional: tell {agent} why, or what to do instead (Alt+R)"),
            };
            row.feedback = Some(cx.new(|cx| InputState::new(window, cx).placeholder(hint)));
        }
    }

    /// A tool card's extra words, its summary, and a running subagent's current step.
    fn tool_header(&self, tool: &ToolRow) -> (Option<String>, String, Option<String>) {
        let sub = tool.subagent.as_ref();
        // A subagent's row says how far along it is.
        let label = sub
            .map(|sub| {
                let tools = sub.tool_uses.map(|n| format!("{n} tool{}", if n == 1 { "" } else { "s" }));
                let tokens = sub.tokens.map(|t| format!("{}k tokens", t / 1000));
                [tools, tokens].into_iter().flatten().collect::<Vec<_>>().join(" · ")
            })
            .filter(|label| !label.is_empty());
        let summary = match sub.and_then(|s| s.agent_type.clone()) {
            Some(agent_type) => format!("{agent_type} · {}", tool.summary),
            None => tool_card::header_summary(&tool.name, &tool.input, &tool.summary, &self.project_dir()),
        };
        let now = sub.and_then(|s| s.now.clone()).filter(|_| tool.status == ToolStatus::Running);
        (label, summary, now)
    }

    fn render_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.ensure_elicitation_inputs(ix, window, cx);
        self.ensure_feedback(ix, window, cx);
        let theme = cx.theme();
        let (border, muted, secondary, accent, accent_fg) =
            (theme.border, theme.muted_foreground, theme.secondary, theme.primary, theme.primary_foreground);
        let mono = theme.mono_font_family.clone();
        let (danger, warning) = (theme.danger, theme.warning);
        let pad = |el: Div| el.w_full().px_4();

        match &self.rows[ix] {
            Row::User(body, _, images) => h_flex()
                .w_full()
                .px_4()
                .justify_end()
                .child(
                    v_flex()
                        .id(("user-message", ix))
                        .context_menu(message_menu(cx.entity().downgrade(), self.message_number(ix)))
                        .max_w(relative(0.8))
                        .gap_2()
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(accent)
                        .text_color(accent_fg)
                        .when(!images.is_empty(), |el| {
                            el.child(h_flex().flex_wrap().gap_2().children(images.iter().map(|image| {
                                // A fixed height lets the width follow the picture, so tall ones
                                // don't sit in a wide box.
                                gpui_kit::img(image.clone()).h(px(160.)).max_w(px(280.)).rounded_md()
                            })))
                        })
                        .child(
                            gpui_kit::base::TextView::new(body)
                                .selectable(true)
                                .style(user_bubble_text_style(theme))
                                .shared_code_block_highlighter(no_code_highlight()),
                        ),
                )
                .into_any_element(),
            Row::Assistant(row) => {
                let thread = cx.entity().downgrade();
                let (link_thread, root) = (thread.clone(), row.root.clone());
                // A reply that is only a summary has no text above its card.
                let text = row.summary.as_ref().is_none_or(|(at, _)| !row.raw[..*at].trim().is_empty());
                pad(v_flex())
                    .gap_2()
                    .when(text, |el| {
                        el.child(
                            TextView::new(&row.body)
                                .selectable(true)
                                .code_block_actions(move |block, _, _| code_block_buttons(block, thread.clone()))
                                .on_link_click(move |url, event, window, cx| {
                                    if let ClickEvent::Mouse(click) = event
                                        && !matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
                                    {
                                        return;
                                    }
                                    // A Markdown file opens in a dialog; anything else as before.
                                    match md_link::target(url, &root) {
                                        Some(file) => {
                                            link_thread.update(cx, |t, cx| t.open_markdown(file, window, cx)).ok();
                                        }
                                        None => cx.open_url(url),
                                    }
                                }),
                        )
                    })
                    .when_some(row.summary.as_ref(), |el, (_, card)| el.child(card.render(cx)))
                    .into_any_element()
            }
            Row::Tool(tool) => {
                let sub = tool.subagent.as_ref();
                let (label, summary, now) = self.tool_header(tool);
                let details = sub.filter(|_| tool.expanded).map(|sub| {
                    v_flex()
                        .gap_1()
                        .font_family(cx.theme().font_family.clone())
                        .children(sub.log.iter().map(|line| {
                            div().text_xs().font_family(mono.clone()).text_color(muted).child(line.clone())
                        }))
                        .when_some(sub.summary.clone(), |el, summary| el.child(div().pt_1().text_sm().child(summary)))
                        .into_any_element()
                });
                let card = tool_card::Card {
                    ix,
                    name: &tool.name,
                    input: &tool.input,
                    summary,
                    status: tool.status,
                    output: tool.output.as_deref(),
                    pictures: &tool.images,
                    label,
                    now,
                    expanded: tool.expanded,
                    details,
                    shell: tool.shell.as_ref(),
                    took: tool.took,
                    scroll: &tool.scroll,
                    picked: self.picked_card.as_ref() == Some(&tool.id),
                    warning: tool.shared.as_ref().map(|shared| self.shared_warning(ix, shared, cx)),
                };
                let actions = tool_card::Actions {
                    toggle: cx.listener(move |this, _, _, cx| this.fold_tool(ix, cx)),
                    expand: cx.listener(move |this, _, window, cx| this.expand_tool(ix, window, cx)),
                    quote: cx.listener(move |this, _, window, cx| this.quote_tool(ix, window, cx)),
                };
                let hint = card.picked.then(|| self.card_hint(tool));
                pad(div())
                    .child(tool_card::render(card, window, cx, actions))
                    .children(hint.map(|hint| {
                        div()
                            .debug_selector(|| "picked-card-keys".into())
                            .pt_1()
                            .text_xs()
                            .text_color(muted)
                            .child(hint)
                    }))
                    .into_any_element()
            }
            Row::Approval(ApprovalRow { kind: ApprovalKind::Question(card), outcome, .. }) => {
                // The questions are answered in the panel below the conversation; this card
                // keeps them in the transcript, and opens the panel again once it's closed.
                let pending = outcome.is_none();
                let (fg, success) = (theme.foreground, theme.success);
                let q_color = questions::color(cx);
                let card_border = if pending { q_color } else { q_color.opacity(0.3) };
                let divider = q_color.opacity(0.3);
                let header_bg = q_color.opacity(if pending { 0.14 } else { 0.08 });
                let inner_radius = px(5.);
                let answered = outcome.as_deref().is_some_and(|o| o.starts_with("Answered:"));
                let header = h_flex()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .bg(header_bg)
                    .rounded_t(inner_radius)
                    .child(gpui_kit::component::Icon::new(questions::ICON).small().text_color(q_color))
                    .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(fg).child(
                        if pending {
                            format!("{} is asking", self.agent_kind.label())
                        } else {
                            format!("{} asked", self.agent_kind.label())
                        },
                    ))
                    .when(answered, |el| {
                        el.child(
                            gpui_kit::component::Icon::new(gpui_kit::assets::IconName::Check)
                                .xsmall()
                                .text_color(success),
                        )
                    });
                // Repeating a long list above the open panel pushes the explanation off screen.
                if pending && !card.dismissed && self.waiting_question() == Some(ix) {
                    return pad(header.rounded_b(inner_radius)).into_any_element();
                }
                let questions = card.questions.iter().enumerate().map(|(n, q)| {
                    // The question wraps beside its header chip rather than running off the card.
                    h_flex()
                        .items_start()
                        .gap_2()
                        .when(!q.header.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .px_1p5()
                                    .rounded_sm()
                                    .bg(secondary)
                                    .text_xs()
                                    .text_color(muted)
                                    .child(self.marked(ix, n * 2, &q.header, cx)),
                            )
                        })
                        .child(
                            div()
                                .debug_selector(|| "asked-question".into())
                                .flex_1()
                                .min_w_0()
                                .text_sm()
                                .text_color(fg)
                                .child(self.marked(ix, n * 2 + 1, &q.question, cx)),
                        )
                });
                pad(div())
                    .child(
                        v_flex()
                            .debug_selector(|| "asked-card".into())
                            .rounded_md()
                            .border_1()
                            .border_color(card_border)
                            .child(header)
                            .child(
                                v_flex()
                                    .gap_2()
                                    .px_3()
                                    .py_2()
                                    .border_t_1()
                                    .border_color(divider)
                                    .rounded_b(inner_radius)
                                    .children(questions)
                                    .map(|el| match outcome {
                                        Some(outcome) => {
                                            let outcome = self.marked(ix, card.questions.len() * 2, outcome, cx);
                                            el.child(div().text_sm().text_color(muted).child(outcome))
                                        }
                                        None => el.child(
                                            h_flex()
                                                .gap_2()
                                                .child(
                                                    Button::new(SharedString::from(format!("answer-{ix}")))
                                                        .primary()
                                                        .small()
                                                        .label("Answer…")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.open_questions(ix, cx)
                                                        })),
                                                )
                                                .child(
                                                    Button::new(SharedString::from(format!("skip-{ix}")))
                                                        .ghost()
                                                        .small()
                                                        .label("Skip")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.decide(ix, Decision::Decline { feedback: None }, cx)
                                                        })),
                                                ),
                                        ),
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            Row::Approval(ApprovalRow { kind: ApprovalKind::Elicitation(card), outcome, .. }) => {
                pad(div()).child(self.render_elicitation(ix, card, outcome.as_ref(), cx)).into_any_element()
            }
            Row::Approval(ApprovalRow { kind: ApprovalKind::Plan(plan), outcome, feedback, .. }) => {
                let pending = outcome.is_none();
                pad(div())
                    .child(
                        v_flex()
                            .gap_2()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(if pending { accent } else { border })
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Claude's plan"))
                            .child(
                                div()
                                    .px_3()
                                    .py_2()
                                    .rounded_md()
                                    .bg(secondary)
                                    .child(TextView::new(plan).selectable(true)),
                            )
                            .map(|el| match outcome {
                                Some(outcome) => el.child(div().text_sm().text_color(muted).child(outcome.clone())),
                                None => el
                                    .when_some(feedback.as_ref(), |el, f| {
                                        el.child(Input::new(f).small()).child(crate::caret::overlay(f))
                                    })
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(
                                                Button::new(SharedString::from(format!("plan-accept-{ix}")))
                                                    .primary()
                                                    .small()
                                                    .child(with_key(
                                                        "Start, accepting edits",
                                                        "Alt+1",
                                                        accent_fg.opacity(0.7),
                                                    ))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.decide(ix, Decision::StartPlan { accept_edits: true }, cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!("plan-ask-{ix}")))
                                                    .small()
                                                    .child(with_key("Start, asking first", "Alt+2", muted))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.decide(ix, Decision::StartPlan { accept_edits: false }, cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!("plan-keep-{ix}")))
                                                    .ghost()
                                                    .small()
                                                    .child(with_key("Keep planning", "Alt+3", muted))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.decide(ix, Decision::Decline { feedback: None }, cx)
                                                    })),
                                            ),
                                    ),
                            }),
                    )
                    .into_any_element()
            }
            Row::Approval(row) => {
                let request = &row.request;
                let summary = tool_summary(&request.tool_name, &request.input);
                let pending = row.outcome.is_none();
                pad(div())
                    .child(
                        v_flex()
                            .gap_2()
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(if pending { accent } else { border })
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child(format!(
                                "{} wants to use {}",
                                self.agent_kind.label(),
                                request.tool_name
                            )))
                            .child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(secondary)
                                    .text_sm()
                                    .font_family(mono)
                                    .child(truncate(&summary, 2000)),
                            )
                            .when_some(request.description.clone().filter(|d| *d != summary), |el, d| {
                                el.child(div().text_sm().text_color(muted).child(d))
                            })
                            .when_some(request.reason.clone(), |el, reason| {
                                el.child(div().text_sm().text_color(warning).child(reason))
                            })
                            .map(|el| match &row.outcome {
                                Some(outcome) => el.child(div().text_sm().text_color(muted).child(outcome.clone())),
                                None => el
                                    .when_some(row.feedback.as_ref(), |el, f| {
                                        el.child(Input::new(f).small()).child(crate::caret::overlay(f))
                                    })
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(
                                                Button::new(SharedString::from(format!("approve-{ix}")))
                                                    .primary()
                                                    .small()
                                                    .child(with_key("Approve", "Ctrl+Y", accent_fg.opacity(0.7)))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.decide(ix, Decision::Approve, cx)
                                                    })),
                                            )
                                            .when(!request.no_standing_grant, |el| {
                                                el.child(
                                                    Button::new(SharedString::from(format!("approve-session-{ix}")))
                                                        .small()
                                                        .child(with_key("Approve for session", "Ctrl+Shift+Y", muted))
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.decide(ix, Decision::ApproveForSession, cx)
                                                        })),
                                                )
                                            })
                                            .child(
                                                Button::new(SharedString::from(format!("decline-{ix}")))
                                                    .small()
                                                    .child(with_key("Decline", "Ctrl+N", muted))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.decide(ix, Decision::Decline { feedback: None }, cx)
                                                    })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!("cancel-{ix}")))
                                                    .ghost()
                                                    .small()
                                                    .child(with_key("Cancel turn", "Esc", muted))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.decide(ix, Decision::Cancel, cx)
                                                    })),
                                            ),
                                    ),
                            }),
                    )
                    .into_any_element()
            }
            Row::Notice(kind, text) => {
                let color = match kind {
                    NoticeKind::Info => muted,
                    NoticeKind::Warning => warning,
                    NoticeKind::Error => danger,
                };
                pad(div()).text_sm().text_color(color).child(text.clone()).into_any_element()
            }
            Row::Footer(text) => pad(div()).text_xs().text_color(muted).child(text.clone()).into_any_element(),
        }
    }
}

/// The transcript fills a definite viewport. Keep its layout and paint across
/// animation ticks, invalidating on thread changes, scrolling and child updates.
struct TranscriptView(WeakEntity<ThreadView>);

impl Render for TranscriptView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(this) = self.0.upgrade() else { return div().into_any_element() };
        let thread = this.read(cx);
        let scroller = thread.scroller.clone();
        let has_messages = thread.rows.iter().any(|row| matches!(row, Row::User(..)));
        let bg = cx.theme().background;
        let transcript = MessageScroller::new("transcript", scroller, move |ix, window, cx| {
            this.update(cx, |thread, cx| {
                let row =
                    if ix < thread.rows.len() { thread.render_row(ix, window, cx) } else { div().into_any_element() };
                // Rows stay centred and no wider than a comfortable reading width.
                h_flex().w_full().justify_center().child(
                    div()
                        .debug_selector(move || format!("transcript-row-{ix}"))
                        .w_full()
                        .max_w(px(MAX_CONVERSATION_WIDTH))
                        .child(row),
                )
            })
        })
        // Match the composer's bottom inset (`pb_2`) between every row and at both ends of the list.
        .with_list_style(StyleRefinement::default().pt_0().pb_2())
        .with_row_style(StyleRefinement::default().pt_2().pb_0())
        .scrollbar(true)
        // The message navigator has its own way to the end.
        .jump_button(!has_messages)
        .with_bottom_fade(bg);

        transcript.into_any_element()
    }
}

impl Render for ThreadView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(view) = &self.council {
            if !self.has_pending_approval() {
                return view.clone().into_any_element();
            }
            let council = view.clone();
            return v_flex()
                .size_full()
                .child(
                    h_flex().p_2().gap_2().child("Thread needs you").child(
                        Button::new("show-pending-thread")
                            .primary()
                            .small()
                            .label("Return to thread")
                            .on_click(move |_, window, cx| council.update(cx, |v, cx| v.hide(window, cx))),
                    ),
                )
                .child(div().flex_1().min_h_0().child(view.clone()))
                .into_any_element();
        }
        let content = self.render_view(window, cx);
        let Some((workspace, id)) = &self.workspace else { return content };
        let Some(workspace) = workspace.upgrade() else { return content };
        let buttons = workspace.read(cx).council_buttons(id, cx);
        if buttons.is_empty() {
            return content;
        }
        v_flex()
            .size_full()
            .child(h_flex().flex_wrap().gap_1().p_1().children(buttons))
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum ActivityKind {
    Static,
    Approval,
    Tool,
    Thinking,
}

impl ThreadView {
    /// What the model is doing when no tool runs: the turn's kind of work, or whether text
    /// is coming in.
    fn model_status(&self) -> &'static str {
        let writing = matches!(self.rows.last(), Some(Row::Assistant(_)));
        let prompt = self.rows.iter().rev().find_map(|row| match row {
            Row::User(_, text, _) => Some(text.trim_start()),
            _ => None,
        });
        let command = prompt.and_then(|p| p.strip_prefix('/')).and_then(|p| p.split_whitespace().next());
        match command {
            Some("compact") => "Compacting",
            Some(c) if c.contains("review") => "Reviewing",
            Some("init") => "Exploring",
            _ if self.mode == PermissionMode::Plan => "Planning",
            _ if writing => "Writing",
            _ => "Thinking",
        }
    }

    /// Only describe live tools. A replayed transcript may end mid-command.
    #[cfg(test)]
    fn activity_label(&self) -> Option<String> {
        self.status_label().1
    }

    fn status_label(&self) -> (ActivityKind, Option<String>) {
        if self.status == Status::AwaitingApproval || (self.agent_kind == AgentKind::Codex && self.agent.is_some()) {
            for row in self.rows.iter().rev() {
                if let Row::Approval(a) = row
                    && a.outcome.is_none()
                {
                    return (
                        ActivityKind::Approval,
                        Some(match a.kind {
                            ApprovalKind::Tool => {
                                format!("Awaiting approval · {}", tool_card::title(&a.request.tool_name))
                            }
                            ApprovalKind::Plan(_) => "Awaiting plan approval".into(),
                            _ => "Waiting for your answer".into(),
                        }),
                    );
                }
            }
        }
        if self.status != Status::Running && self.background.is_empty() {
            return (ActivityKind::Static, None);
        }
        if self.summarizing.is_some() {
            return (ActivityKind::Static, Some("Preparing handoff…".into()));
        }
        let mut foreground = self.status == Status::Running;
        for row in self.rows.iter().rev() {
            if matches!(row, Row::Footer(_)) {
                foreground = false;
                if self.background.is_empty() {
                    break;
                }
            }
            if let Row::Tool(tool) = row
                && tool.started.is_some()
                && (foreground || self.background.contains(&tool.id))
                && (tool.status == ToolStatus::Running || tool.background.as_ref().is_some_and(|b| b.ended.is_none()))
            {
                let title = if tool.background.is_some() && tool_card::is_terminal(&tool.name) {
                    "Running in background".into()
                } else {
                    crate::working::tool_status(&tool.name)
                };
                return (ActivityKind::Tool, Some(format!("{title}…")));
            }
        }
        if self.status != Status::Running {
            return (ActivityKind::Static, None);
        }
        let secs = self.last_active.elapsed().as_secs();
        if secs < 15 {
            return (ActivityKind::Thinking, Some(format!("{}…", self.model_status())));
        }
        let elapsed = if secs < 60 { format!("{secs}s") } else { format!("{}m {}s", secs / 60, secs % 60) };
        (ActivityKind::Thinking, Some(format!("Waiting for {} · No activity for {elapsed}…", self.agent_kind.label())))
    }

    fn render_view(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.restore_given_back(window, cx);
        self.refresh_find(cx);
        let bg = cx.theme().background;
        let (kind, activity) = self.status_label();
        let working = (kind == ActivityKind::Tool
            || (self.status == Status::Running && kind != ActivityKind::Approval))
            .then(|| crate::working::phase(window, cx, kind == ActivityKind::Thinking));
        let accent = match working {
            Some(step) => crate::working::color(step, cx.theme().primary),
            None if kind == ActivityKind::Approval || self.status == Status::AwaitingApproval => cx.theme().warning,
            None => cx.theme().primary,
        };
        let spinner = activity.map(|label| {
            div()
                .debug_selector(|| "current-activity".into())
                .id("current-activity")
                .test_support()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(accent)
                .truncate()
                .child(label)
                .into_any_element()
        });

        let nav = self.message_nav(cx);
        let has_messages = nav.count > 0;
        // Running tool titles and dots are inside the transcript. Replaying its cached
        // paint would freeze those colours. Keep caching during ordinary thinking.
        let transcript = if kind == ActivityKind::Tool {
            self.transcript_view.clone().into_any_element()
        } else {
            self.transcript_view.clone().cached(StyleRefinement::default().size_full()).into_any_element()
        };

        let menus = self.menus.clone();
        let (account_id, account_name, mode) = (self.account_id.clone(), self.account_name.clone(), self.mode);
        let thread = cx.entity();

        let (agent_kind, fresh) = (self.agent_kind, self.is_fresh());
        let can_transfer = self.can_transfer();
        let empty_context = self.plain.is_empty();
        let [account_button, mode_button, model_button] = &self.menu_buttons;
        let key = |text: &str, id: &str, cx: &App| crate::keybindings::tooltip(text, id, cx);
        let account_menu = Button::new("account-menu")
            .track_focus(account_button)
            .tooltip(key("Agent and account", "account_menu", cx))
            .ghost()
            .xsmall()
            .label(match agent_kind {
                AgentKind::Claude => format!("Claude · {account_name}"),
                other => other.label().to_string(),
            })
            .icon(gpui_kit::assets::IconName::ChevronDown)
            .dropdown_menu({
                let (menus, thread, account_id, account_name) =
                    (menus.clone(), thread.clone(), account_id, account_name);
                move |menu, _window, _cx| {
                    let mut menu = menu;
                    if menus.agents.len() > 1 {
                        menu = menu.label(if fresh {
                            "Agent"
                        } else if empty_context {
                            "No conversation to hand off"
                        } else if can_transfer {
                            "Send context and continue with"
                        } else {
                            "Stop work before handing off"
                        });
                        for kind in &menus.agents {
                            let (thread, kind) = (thread.clone(), *kind);
                            let label = if fresh || kind == agent_kind {
                                kind.label().to_string()
                            } else {
                                let target_mode = match (kind, mode) {
                                    (AgentKind::Codex, PermissionMode::Plan) => PermissionMode::Ask,
                                    _ => mode,
                                };
                                let permission = crate::agent::ModeChoice::defaults(kind)
                                    .into_iter()
                                    .find(|choice| choice.mode == target_mode)
                                    .map_or_else(|| mode.label().to_string(), |choice| choice.name);
                                format!("{} · {}", kind.label(), permission)
                            };
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .checked(kind == agent_kind)
                                    .disabled(!fresh && (!can_transfer || kind == agent_kind))
                                    .on_click(move |_, _, cx| {
                                        thread.update(cx, |_, cx| {
                                            cx.emit(if fresh {
                                                ThreadAction::SwitchAgent(kind)
                                            } else {
                                                ThreadAction::ContinueWith(kind)
                                            })
                                        })
                                    }),
                            );
                        }
                        let t = thread.clone();
                        menu = menu.item(
                            PopupMenuItem::new(format!(
                                "Use {} for new threads in {}",
                                agent_kind.label(),
                                menus.project_name
                            ))
                            .checked(agent_kind == menus.project_agent)
                            .on_click(move |_, _, cx| t.update(cx, |_, cx| cx.emit(ThreadAction::MakeAgentDefault))),
                        );
                        menu = menu.separator();
                    }
                    if agent_kind != AgentKind::Claude {
                        let (t1, t2) = (thread.clone(), thread.clone());
                        return menu
                            .item(
                                PopupMenuItem::new(format!("Sign in to {}…", agent_kind.label()))
                                    .on_click(move |_, _, cx| t1.update(cx, |_, cx| cx.emit(ThreadAction::LogIn))),
                            )
                            .item(
                                PopupMenuItem::new("Manage accounts…").on_click(move |_, _, cx| {
                                    t2.update(cx, |_, cx| cx.emit(ThreadAction::OpenAccounts))
                                }),
                            );
                    }
                    let mut menu = menu.label("Account");
                    for (id, name) in &menus.accounts {
                        let (thread, id) = (thread.clone(), id.clone());
                        menu = menu.item(PopupMenuItem::new(name.clone()).checked(id == account_id).on_click(
                            move |_, _, cx| thread.update(cx, |_, cx| cx.emit(ThreadAction::SwitchAccount(id.clone()))),
                        ));
                    }
                    let (t1, t2, t3) = (thread.clone(), thread.clone(), thread.clone());
                    menu.separator()
                        .item(
                            PopupMenuItem::new(format!("Use {account_name} for new threads in {}", menus.project_name))
                                .checked(account_id == menus.project_account)
                                .on_click(move |_, _, cx| {
                                    t1.update(cx, |_, cx| cx.emit(ThreadAction::MakeAccountDefault))
                                }),
                        )
                        .item(
                            PopupMenuItem::new(format!("Log in to {account_name}…"))
                                .on_click(move |_, _, cx| t2.update(cx, |_, cx| cx.emit(ThreadAction::LogIn))),
                        )
                        .item(
                            PopupMenuItem::new("Manage accounts…")
                                .on_click(move |_, _, cx| t3.update(cx, |_, cx| cx.emit(ThreadAction::OpenAccounts))),
                        )
                }
            });

        let (modes, mode_name) = (self.modes(), self.mode_choice(mode).name);
        let described = modes.iter().any(|m| !m.description.is_empty());
        let mode_menu = Button::new("mode-menu")
            .track_focus(mode_button)
            .tooltip(key("Permission mode", "mode_menu", cx))
            .ghost()
            .xsmall()
            .label(mode_name.clone())
            .icon(gpui_kit::assets::IconName::ChevronDown)
            .dropdown_menu({
                let (menus, thread) = (menus.clone(), thread.clone());
                move |menu, _window, _cx| {
                    let mut menu = menu.label(format!("Permission mode ({})", agent_kind.label()));
                    // An agent's own modes come with what they do, two lines each like models.
                    if described {
                        menu = menu.min_w(px(MODEL_MENU_WIDTH)).max_w(px(MODEL_MENU_WIDTH));
                    }
                    for choice in &modes {
                        let (thread, m) = (thread.clone(), choice.mode);
                        let item = if choice.description.is_empty() {
                            PopupMenuItem::new(choice.name.clone())
                        } else {
                            let (name, description) = (choice.name.clone(), choice.description.clone());
                            PopupMenuItem::element(move |_, cx| {
                                let muted = cx.theme().muted_foreground;
                                v_flex()
                                    .w(px(MODEL_MENU_WIDTH - 56.0))
                                    .py_0p5()
                                    .child(div().text_sm().child(name.clone()))
                                    .child(div().text_xs().text_color(muted).child(description.clone()))
                            })
                        };
                        menu = menu.item(
                            item.checked(m == mode)
                                .on_click(move |_, _, cx| thread.update(cx, |t, cx| t.set_mode(m, cx))),
                        );
                    }
                    let thread = thread.clone();
                    menu.separator().item(
                        PopupMenuItem::new(format!("Use {mode_name} for new threads in {}", menus.project_name))
                            .checked(mode == menus.project_mode)
                            .on_click(move |_, _, cx| {
                                thread.update(cx, |_, cx| cx.emit(ThreadAction::MakeModeDefault))
                            }),
                    )
                }
            });

        let model_menu = Button::new("model-menu")
            .track_focus(model_button)
            .tooltip(key("Model and effort", "model_menu", cx))
            .ghost()
            .xsmall()
            .label(self.model_label())
            .icon(gpui_kit::assets::IconName::ChevronDown)
            .dropdown_menu({
                let (menus, thread) = (menus, thread);
                let (choice, effort) = (self.model_choice.clone(), self.effort.clone());
                let efforts = self.model_info().map(|m| m.efforts.clone()).unwrap_or_default();
                move |menu, _window, _cx| {
                    // Two lines per model: its name, then its description (long on some accounts,
                    // with pricing), wrapping inside a fixed-width menu.
                    let mut menu = menu.min_w(px(MODEL_MENU_WIDTH)).max_w(px(MODEL_MENU_WIDTH)).label("Model");
                    for model in &menus.models {
                        let (thread, value) = (thread.clone(), model.value.clone());
                        let picked = choice.as_deref().unwrap_or("default") == model.value;
                        let (name, description) = model_menu_text(model);
                        let item = PopupMenuItem::element(move |_, cx| {
                            let muted = cx.theme().muted_foreground;
                            v_flex()
                                .w(px(MODEL_MENU_WIDTH - 56.0))
                                .py_0p5()
                                .child(div().text_sm().child(name.clone()))
                                .when(!description.is_empty(), |el| {
                                    el.child(div().text_xs().text_color(muted).child(description.clone()))
                                })
                        });
                        menu = menu.item(item.checked(picked).on_click(move |_, _, cx| {
                            let value = (value != "default").then(|| value.clone());
                            thread.update(cx, |t, cx| t.set_model_choice(value, cx))
                        }));
                    }
                    if !efforts.is_empty() {
                        menu = menu.separator().label("Effort");
                        let t = thread.clone();
                        menu = menu.item(
                            PopupMenuItem::new("Model's default")
                                .checked(effort.is_none())
                                .on_click(move |_, _, cx| t.update(cx, |t, cx| t.set_effort(None, cx))),
                        );
                        for level in &efforts {
                            let (thread, level) = (thread.clone(), level.clone());
                            menu = menu.item(
                                PopupMenuItem::new(capitalize(&level))
                                    .checked(effort.as_deref() == Some(level.as_str()))
                                    .on_click(move |_, _, cx| {
                                        let level = level.clone();
                                        thread.update(cx, |t, cx| t.set_effort(Some(level), cx))
                                    }),
                            );
                        }
                    }
                    if agent_kind != AgentKind::Claude {
                        return menu;
                    }
                    let is_default = choice == menus.project_model && effort == menus.project_effort;
                    let thread = thread.clone();
                    menu.separator().item(
                        PopupMenuItem::new(format!("Use for new threads in {}", menus.project_name))
                            .checked(is_default)
                            .on_click(move |_, _, cx| {
                                thread.update(cx, |_, cx| cx.emit(ThreadAction::MakeModelDefault))
                            }),
                    )
                }
            });

        let attach = Button::new("attach")
            .ghost()
            .xsmall()
            .icon(gpui_kit::assets::IconName::Paperclip)
            .tooltip("Attach images or files (or paste or drop them here)")
            .on_click(cx.listener(|this, _, window, cx| this.pick_files(window, cx)));

        let status_strip =
            (!fresh).then(|| self.render_status_strip(spinner, has_messages.then_some(&nav), cx)).flatten();
        let questions = self.render_questions(window, cx);
        let asking = questions.is_some();
        let card = questions.unwrap_or_else(|| {
            self.render_composer_card(status_strip, attach, account_menu, mode_menu, model_menu, cx).into_any_element()
        });
        if fresh {
            return self.render_intro(card, window, cx).into_any_element();
        }

        let mut key_context = KeyContext::default();
        key_context.add(CONTEXT);
        // Not behind a question panel, which has keys of its own.
        if self.question_focus().is_none() {
            if self.pending_card(false, window, cx).is_some() {
                key_context.add(PERMISSION_CONTEXT);
            }
            if self.pending_card(true, window, cx).is_some() {
                key_context.add(PLAN_CONTEXT);
            }
            if self.picked_row().is_some() {
                key_context.add(CARD_CONTEXT);
            }
        }
        if self.next_to_send_now().is_some() {
            key_context.add(WAITING_CONTEXT);
        }
        v_flex()
            .key_context(key_context)
            .on_action(cx.listener(|this, _: &FirstMessage, _, cx| this.step_message(MessageStep::First, cx)))
            .on_action(cx.listener(|this, _: &PreviousMessage, _, cx| this.step_message(MessageStep::Previous, cx)))
            .on_action(cx.listener(|this, _: &NextMessage, _, cx| this.step_message(MessageStep::Next, cx)))
            .on_action(cx.listener(|this, _: &LastMessage, _, cx| this.step_message(MessageStep::Last, cx)))
            .on_action(cx.listener(|this, _: &Rewind, _, cx| {
                // The message picked with Alt+Up and Alt+Down, else the latest.
                let picked = this.message_pin;
                cx.emit(ThreadAction::Rewind(picked));
            }))
            .on_action(cx.listener(|this, _: &TurnChanges, _, cx| {
                if let Some(n) = this.message_pin.or(this.message_rows().len().checked_sub(1)) {
                    cx.emit(ThreadAction::TurnChanges(n));
                }
            }))
            .on_action(cx.listener(|this, _: &FindNext, window, cx| this.find_next(window, cx)))
            .on_action(cx.listener(|this, _: &FindPrevious, window, cx| this.find_previous(window, cx)))
            .on_action(cx.listener(|this, _: &ApprovePermission, window, cx| {
                this.answer_permission(Decision::Approve, window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeclinePermission, window, cx| {
                this.answer_permission(Decision::Decline { feedback: None }, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ApprovePermissionForSession, window, cx| {
                this.answer_permission(Decision::ApproveForSession, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GiveReason, window, cx| this.give_reason(window, cx)))
            .on_action(cx.listener(|this, _: &StartPlanAccepting, window, cx| {
                this.answer_permission(Decision::StartPlan { accept_edits: true }, window, cx)
            }))
            .on_action(cx.listener(|this, _: &StartPlanAsking, window, cx| {
                this.answer_permission(Decision::StartPlan { accept_edits: false }, window, cx)
            }))
            .on_action(cx.listener(|this, _: &KeepPlanning, window, cx| {
                this.answer_card(true, Decision::Decline { feedback: None }, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousCard, _, cx| this.step_card(true, cx)))
            .on_action(cx.listener(|this, _: &NextCard, _, cx| this.step_card(false, cx)))
            .on_action(cx.listener(|this, _: &FoldCard, _, cx| {
                if let Some(ix) = this.picked_row() {
                    this.fold_tool(ix, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenCard, window, cx| {
                if let Some(ix) = this.picked_row() {
                    this.expand_tool(ix, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &QuoteCard, window, cx| {
                if let Some(ix) = this.picked_row() {
                    this.leave_card(cx);
                    this.quote_tool(ix, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ScrollCardUp, _, cx| {
                if !this.scroll_card(true, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ScrollCardDown, _, cx| {
                if !this.scroll_card(false, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &LeaveCard, _, cx| this.leave_card(cx)))
            .on_action(cx.listener(|this, _: &SendWaitingNow, _, cx| {
                if let Some(id) = this.next_to_send_now().map(|w| w.id.clone()) {
                    this.send_now(&id, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CancelPermission, window, cx| {
                if this.mention.take().is_some() || this.command_picker.take().is_some() {
                    cx.notify();
                } else {
                    this.answer_permission(Decision::Cancel, window, cx);
                }
            }))
            .relative()
            .size_full()
            .bg(bg)
            .children(self.render_find(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .debug_selector(|| "thread-transcript".into())
                    .child(transcript)
                    .when(has_messages, |el| el.child(self.render_transcript_watch(cx))),
            )
            .children(self.render_waiting(cx).map(|waiting| {
                h_flex()
                    .w_full()
                    .justify_center()
                    .child(div().w_full().max_w(px(MAX_CONVERSATION_WIDTH)).px_3().child(waiting))
            }))
            .child(
                h_flex()
                    .w_full()
                    .justify_center()
                    .pb_2()
                    .when(asking, |el| el.items_stretch().max_h(relative(0.45)).min_h_0())
                    // Same width and inset as the messages above, so the edges line up.
                    .child(
                        div()
                            .w_full()
                            .max_w(px(MAX_CONVERSATION_WIDTH))
                            .px_3()
                            .when(asking, |el| el.flex().flex_col().min_h_0())
                            .child(card),
                    ),
            )
            .into_any_element()
    }

    /// Messages sent while the agent was busy, kept above the composer until the agent reads
    /// them: each says what it waits for, with Edit (back into the prompt box) and Send now.
    fn render_waiting(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        use gpui_kit::{assets::IconName, component::Icon};
        if self.waiting.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let (muted, secondary, border) = (theme.muted_foreground, theme.secondary, theme.border);
        let accent_fg = theme.primary_foreground;
        let agent = self.agent_kind.label();
        // The keys act on one message each; their hints go on that message's buttons.
        let send_now_key = self.next_to_send_now().map(|w| w.id.clone());
        let edit_key = self.next_to_edit().map(|w| w.id.clone());
        let labelled = |label: &'static str, key: Option<&'static str>, hint: Hsla| {
            h_flex()
                .items_center()
                .gap_1p5()
                .child(label)
                .children(key.map(|key| div().text_xs().text_color(hint).child(key)))
        };
        let cards = self.waiting.iter().map(|message| {
            let (icon, status) = if message.withdrawing {
                (IconName::LoaderCircle, "Taking it back…".to_string())
            } else if message.sending_now {
                (IconName::LoaderCircle, "Sending now…".to_string())
            } else if message.handed {
                (IconName::CircleDashed, format!("Waiting · {agent} reads it after its current step"))
            } else {
                (IconName::CircleDashed, format!("Waiting · sent when {agent} finishes this turn"))
            };
            let images = message.attachments.len();
            let text = match (message.text.trim().is_empty(), images) {
                (true, n) => format!("{n} image{}", if n == 1 { "" } else { "s" }),
                (false, 0) => message_line(&message.text, 280),
                (false, n) => {
                    format!("{} · {n} image{}", message_line(&message.text, 240), if n == 1 { "" } else { "s" })
                }
            };
            let busy = message.withdrawing || message.sending_now;
            let (edit_id, now_id) = (message.id.clone(), message.id.clone());
            h_flex().w_full().justify_end().child(
                v_flex()
                    .debug_selector(|| "waiting-message".into())
                    .max_w(relative(0.8))
                    .gap_1()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(border)
                    .bg(secondary.opacity(0.5))
                    .child(div().text_sm().opacity(0.75).child(text))
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .text_xs()
                            .text_color(muted)
                            .child(Icon::new(icon).xsmall())
                            .child(div().flex_1().min_w_0().child(status))
                            .when(!busy, |el| {
                                el.child(
                                    Button::new(SharedString::from(format!("waiting-edit-{}", message.id)))
                                        .ghost()
                                        .xsmall()
                                        .child(labelled(
                                            "Edit",
                                            (edit_key.as_ref() == Some(&message.id)).then_some("↑"),
                                            muted.opacity(0.8),
                                        ))
                                        .tooltip("Take it back into the prompt box")
                                        .on_click(cx.listener(move |this, _, _, cx| this.edit_waiting(&edit_id, cx))),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("waiting-now-{}", message.id)))
                                        .primary()
                                        .xsmall()
                                        .child(labelled(
                                            "Send now",
                                            (send_now_key.as_ref() == Some(&message.id)).then_some("Ctrl+Enter"),
                                            accent_fg.opacity(0.7),
                                        ))
                                        .tooltip(format!("Have {agent} read it now, interrupting what it's doing"))
                                        .on_click(cx.listener(move |this, _, _, cx| this.send_now(&now_id, cx))),
                                )
                            }),
                    ),
            )
        });
        Some(v_flex().w_full().gap_2().pb_2().children(cards).into_any_element())
    }

    /// Watches the transcript bounds so a scroll or click in the conversation ends a message pick
    /// from the navigator.
    fn render_transcript_watch(&self, cx: &mut Context<Self>) -> AnyElement {
        let frame = self.transcript_bounds.clone();
        let pinned = self.message_pin.is_some();
        let view = cx.entity().downgrade();
        canvas(
            {
                let frame = frame.clone();
                move |bounds, _, _| frame.set(bounds)
            },
            move |_, _, window, _| {
                if !pinned {
                    return;
                }
                let unpin = move |at: Point<Pixels>, phase: DispatchPhase, cx: &mut App| {
                    if phase == DispatchPhase::Capture && frame.get().contains(&at) {
                        view.update(cx, |t, cx| t.unpin_message(cx)).ok();
                    }
                };
                let on_press = unpin.clone();
                window.on_mouse_event(move |e: &ScrollEvent, phase, _, cx| unpin(e.position, phase, cx));
                window.on_mouse_event(move |e: &MouseDownEvent, phase, _, cx| on_press(e.position, phase, cx));
            },
        )
        .absolute()
        .inset_0()
        .size_full()
        .into_any_element()
    }

    /// A slim docked header strip on the composer card: the working spinner on the left and the
    /// message navigator on the right. Sharing one row keeps the bottom compact and avoids any
    /// layout jump when a turn starts or ends.
    fn render_status_strip(
        &self,
        spinner: Option<AnyElement>,
        nav: Option<&MessageNav>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if spinner.is_none() && nav.is_none() {
            return None;
        }
        let theme = cx.theme();
        let (border, bg) = (theme.border, theme.background);
        let nav = nav.map(|nav| self.render_message_nav(nav, cx));
        Some(
            h_flex()
                .w_full()
                .min_h(px(28.))
                .items_center()
                .gap_2()
                .px_2()
                .py_0p5()
                .rounded_t(px(11.))
                .bg(bg.opacity(0.55))
                .border_b_1()
                .border_color(border)
                .when_some(spinner, |el, s| {
                    el.child(div().min_w_0().max_w(relative(0.55)).overflow_hidden().pl_1().child(s))
                })
                .child(div().flex_1().min_w_0().flex().justify_end().children(nav))
                .into_any_element(),
        )
    }

    /// Controls in the composer's top strip for reading back through what the user sent:
    /// First/Last (when there are more than two), Previous, which message this is (a list of them
    /// all when clicked), Next, and a jump to the end of the conversation.
    fn render_message_nav(&self, nav: &MessageNav, cx: &mut Context<Self>) -> AnyElement {
        use gpui_kit::assets::IconName;
        let theme = cx.theme();
        let (border, radius, muted) = (theme.border, theme.radius_full(), theme.muted_foreground);
        let texts = self.message_texts();
        // Its label once the helper model has written one, else how it starts.
        let names: Vec<(Option<String>, String)> = texts
            .iter()
            .enumerate()
            .map(|(n, text)| (self.labels.get(&n).cloned(), message_line(text, MESSAGE_MENU_LINE)))
            .collect();
        let short = |n: usize| match &names[n] {
            (Some(label), _) => one_line(label, MESSAGE_LABEL),
            (None, _) => message_line(&texts[n], MESSAGE_LABEL),
        };
        let label = match nav.current {
            Some(n) => format!("{}/{} · {}", n + 1, nav.count, short(n)),
            None if nav.count == 1 => "1 message".to_string(),
            None => format!("{} messages", nav.count),
        };
        let scrolled_up = self.scroller.read(cx).is_scrolled_up();
        let show_ends = nav.count > 2;
        let button = |id: &'static str, icon: IconName, tip: &str, key: &str, disabled: bool| {
            Button::new(id)
                .ghost()
                .xsmall()
                .icon(icon)
                .tooltip(crate::keybindings::tooltip(tip, key, cx))
                .rounded(radius)
                .disabled(disabled)
        };
        let step = |step: MessageStep| cx.listener(move |this, _, _, cx| this.step_message(step, cx));
        let first = button("message-first", IconName::ArrowUpToLine, "First message", "first_message", false)
            .on_click(step(MessageStep::First));
        let previous = button(
            "message-previous",
            IconName::ChevronUp,
            "Previous message",
            "previous_message",
            nav.previous.is_none(),
        )
        .on_click(step(MessageStep::Previous));
        let next = button("message-next", IconName::ChevronDown, "Next message", "next_message", nav.next.is_none())
            .on_click(step(MessageStep::Next));
        let last = button("message-last", IconName::ArrowDownToLine, "Last message", "last_message", false)
            .on_click(step(MessageStep::Last));
        let end = Button::new("message-end")
            .ghost()
            .xsmall()
            .icon(IconName::ArrowDown)
            .tooltip("Jump to latest")
            .rounded(radius)
            .disabled(!scrolled_up)
            .on_click(cx.listener(|this, _, _, cx| {
                this.message_pin = None;
                this.scroller.update(cx, |s, cx| s.scroll_to_end(cx));
            }));
        let find = button("message-find", IconName::Search, "Find in this thread", "find_next", false)
            .on_click(cx.listener(|this, _, window, cx| this.find_next(window, cx)));
        let (thread, current) = (cx.entity(), nav.current);
        let list = Button::new("message-list").ghost().xsmall().label(label).rounded(radius).dropdown_menu_with_anchor(
            Anchor::BottomRight,
            move |menu, _, _| {
                let mut menu = menu
                    .scrollable(true)
                    .max_h(px(420.))
                    .min_w(px(MESSAGE_MENU_WIDTH))
                    .max_w(px(MESSAGE_MENU_WIDTH))
                    .label("Your messages");
                for (n, (label, start)) in names.iter().enumerate() {
                    let thread = thread.clone();
                    // A labelled message shows its label, with how it starts under it.
                    let item = match label {
                        Some(label) => {
                            let (title, start) = (format!("{}. {label}", n + 1), start.clone());
                            PopupMenuItem::element(move |_, _| {
                                v_flex()
                                    .w(px(MESSAGE_MENU_WIDTH - 56.0))
                                    .py_0p5()
                                    .child(div().text_sm().child(title.clone()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .whitespace_nowrap()
                                            .child(start.clone()),
                                    )
                            })
                        }
                        None => PopupMenuItem::new(format!("{}. {start}", n + 1)),
                    };
                    menu = menu.item(item.checked(current == Some(n)).on_click(move |_, _, cx| {
                        thread.update(cx, |t, cx| t.go_to_message(n, cx));
                    }));
                }
                menu
            },
        );

        h_flex()
            .debug_selector(|| "message-nav".into())
            .id("message-nav")
            .test_support()
            .min_w_0()
            .max_w_full()
            .items_center()
            .gap_0p5()
            .when(show_ends, |el| el.child(div().flex_shrink_0().child(first)))
            .child(div().flex_shrink_0().child(previous))
            .child(div().min_w_0().overflow_hidden().flex().text_color(muted).child(list))
            .child(div().flex_shrink_0().child(next))
            .when(show_ends, |el| el.child(div().flex_shrink_0().child(last)))
            .child(div().flex_shrink_0().w_px().h_3p5().mx_0p5().bg(border))
            .child(div().flex_shrink_0().child(find))
            .when_some(self.watching.clone(), |el, (label, status)| {
                el.child(
                    Button::new("watching")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Eye)
                        .label(label)
                        .tooltip(format!("Watching {status}. Click to stop."))
                        .rounded(radius)
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(ThreadAction::Watch(crate::watch::Target::Off));
                        })),
                )
            })
            .child(div().flex_shrink_0().child(end))
            .into_any_element()
    }

    /// The prompt card: an optional docked top status strip (working spinner + message navigator),
    /// attachments, the prompt, and a row of menus with a round send button (a red stop button
    /// while the agent works). The same card on the start screen and in a session.
    fn render_composer_card(
        &self,
        header: Option<AnyElement>,
        attach: impl IntoElement,
        account_menu: impl IntoElement,
        mode_menu: impl IntoElement,
        model_menu: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, card, danger) = (theme.border, theme.muted_foreground, theme.secondary, theme.danger);
        let (accent, accent_fg) = (theme.primary, theme.primary_foreground);
        let blocked = self.cached_block_reason(cx);
        let can_send = (self.agent.is_some() || self.backend.is_some()) && blocked.is_none();
        let fresh = self.is_fresh();
        let button = div()
            .flex_none()
            .map(|el| if fresh { el.size_8() } else { el.size_7() })
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .when(can_send || self.status != Status::Idle, |el| el.cursor_pointer());
        let send = if self.status != Status::Idle {
            // The theme's red, so stopping reads as stopping.
            let (stop, stop_fg) = (theme.danger, theme.danger_foreground);
            button
                .id("stop")
                .bg(stop)
                .child(div().flex_none().size(px(STOP_SIZE)).rounded(px(2.)).bg(stop_fg))
                .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx)))
        } else {
            button
                .id("send")
                .text_color(accent_fg)
                .bg(if can_send { accent } else { muted })
                .child(gpui_kit::component::Icon::new(gpui_kit::assets::IconName::ArrowUp).small())
                .when(can_send, |el| el.on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))))
        };

        let blocked_banner = blocked.map(|reason| {
            h_flex()
                .id("account-blocked-banner")
                .test_support()
                .w_full()
                .gap_2()
                .px_3()
                .py_2()
                .items_center()
                .bg(danger.opacity(0.12))
                .border_b_1()
                .border_color(danger.opacity(0.35))
                .child(div().flex_1().min_w_0().text_xs().text_color(danger).child(reason))
                .child(
                    Button::new("open-accounts-from-composer")
                        .xsmall()
                        .outline()
                        .label("Accounts")
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ThreadAction::OpenAccounts))),
                )
        });

        let body = v_flex()
            .w_full()
            .map(|el| if fresh { el.gap_2().p_3() } else { el.gap_1().px_3().py_2() })
            .children(self.render_attachments(cx))
            // Roomier on the start screen; in a session it grows with what's typed.
            .child(div().when(fresh, |el| el.min_h(px(64.))).child(self.prompt_box(false, cx)))
            // The prompt sits on the card, so typed letters grow in over its colour.
            .child(crate::caret::overlay_growing(&self.prompt, card))
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .text_color(muted)
                    .child(attach)
                    .child(account_menu)
                    .child(mode_menu)
                    .child(div().flex_1())
                    .child(model_menu)
                    .child(send),
            );

        self.composer_frame(cx)
            .debug_selector(|| "composer-card".into())
            .id("composer-card")
            .test_support()
            .w_full()
            .rounded_xl()
            .overflow_hidden()
            .border_1()
            .border_color(if blocked_banner.is_some() { danger.opacity(0.55) } else { border })
            .bg(card)
            .children(blocked_banner)
            .children(header)
            .child(body)
    }

    /// Before the first message: a heading, a large prompt card, and where the session will run.
    /// Like T3 Code's new-session screen.
    fn render_intro(&self, card: impl IntoElement, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (bg, muted, fg) = (theme.background, theme.muted_foreground, theme.foreground);
        let project = if self.menus.project_name.is_empty() {
            "this project".to_string()
        } else {
            self.menus.project_name.clone()
        };
        let footnote = |icon: gpui_kit::assets::IconName, text: String| {
            h_flex()
                .gap_1()
                .text_xs()
                .text_color(muted)
                .child(gpui_kit::component::Icon::new(icon).xsmall())
                .child(text)
        };

        let recent = self
            .workspace
            .as_ref()
            .and_then(|(owner, id)| owner.update(cx, |w, cx| w.recent_threads(id, window, cx)).ok().flatten());
        v_flex()
            .size_full()
            .bg(bg)
            .items_center()
            .id("thread-intro")
            .overflow_y_scroll()
            .px_6()
            .py_4()
            .child(div().flex_1())
            .child(
                v_flex()
                    .w_full()
                    .flex_none()
                    .max_w(px(MAX_CONVERSATION_WIDTH - 80.0))
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .pb_4()
                            .flex()
                            .justify_center()
                            .text_3xl()
                            .text_color(fg)
                            .child(format!("What should we build in {project}?")),
                    )
                    .child(card)
                    .child(
                        h_flex()
                            .px_2()
                            .gap_4()
                            .child(footnote(gpui_kit::assets::IconName::Folder, self.menus.project_dir.clone()))
                            .child(div().flex_1())
                            .when_some(self.menus.branch.clone(), |el, branch| {
                                el.child(
                                    Button::new("new-worktree")
                                        .ghost()
                                        .xsmall()
                                        .icon(gpui_kit::assets::IconName::GitBranchPlus)
                                        .label("New worktree")
                                        .tooltip("Start this thread on its own branch and folder")
                                        .on_click(|_, window, cx| {
                                            window.dispatch_action(Box::new(crate::workspace::NewWorktree), cx)
                                        }),
                                )
                                .child(footnote(gpui_kit::assets::IconName::GitBranch, branch))
                            })
                            .child(footnote(gpui_kit::assets::IconName::Shield, self.mode_choice(self.mode).name)),
                    )
                    .children(recent),
            )
            .child(div().flex_1())
    }
}

/// gpui's image format for a media type (`image/png` ...); PNG when unknown.
/// The menu of one of the user's messages.
fn message_menu(
    thread: WeakEntity<ThreadView>,
    message: usize,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _, _| {
        let item = |label: &str, action: ThreadAction| {
            let thread = thread.clone();
            PopupMenuItem::new(label.to_owned()).on_click(move |_, _, cx| {
                let _ = thread.update(cx, |_, cx| cx.emit(action.clone()));
            })
        };
        menu.item(item("Go back to here or fork…", ThreadAction::Rewind(Some(message))))
            .item(item("Show what this turn changed", ThreadAction::TurnChanges(message)))
    }
}

fn image_format(media_type: &str) -> gpui_kit::ImageFormat {
    match media_type {
        "image/jpeg" | "image/jpg" => gpui_kit::ImageFormat::Jpeg,
        "image/gif" => gpui_kit::ImageFormat::Gif,
        "image/webp" => gpui_kit::ImageFormat::Webp,
        _ => gpui_kit::ImageFormat::Png,
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// A thread title from its first prompt: the first line, shortened.
pub fn title_from(prompt: &str) -> String {
    let line = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("New thread").trim();
    truncate(line, 60)
}

/// One line describing a tool call, e.g. the command for Bash or the path for Edit.
pub fn tool_summary(name: &str, input: &Value) -> String {
    let field = |key: &str| input.get(key).and_then(Value::as_str).map(str::to_owned);
    let found = match name {
        "Bash" | "exec_command" | "Guardian Review" => Some(tool_card::action_summary(name, input)),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => field("file_path").or(field("notebook_path")),
        "Glob" | "Grep" => field("pattern"),
        "WebFetch" => field("url"),
        "WebSearch" => field("query"),
        "Task" | "Agent" => field("description"),
        "TodoWrite" => input.get("todos").and_then(Value::as_array).map(|t| format!("{} tasks", t.len())),
        "ReportFindings" => Some(crate::tool_card::findings_text(input)),
        _ => None,
    };
    found.unwrap_or_else(|| truncate(&input.to_string(), 160))
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// "claude-opus-5-5" -> "Opus 5.5"
pub fn short_model(model: &str) -> String {
    let parts: Vec<&str> = model.trim_start_matches("claude-").split('-').collect();
    match parts.as_slice() {
        [family, major, minor, ..] if major.chars().all(|c| c.is_ascii_digit()) => {
            let mut name = family.to_string();
            if let Some(first) = name.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            format!("{name} {major}.{minor}")
        }
        _ => model.to_string(),
    }
}

/// A model's two menu lines. The version goes in the title ("Opus 5.5") and leaves the
/// description, when the description starts with it ("Opus 5.5 · Best for ..."). The default
/// entry keeps its name and gets the version only if the description doesn't already say it.
pub fn model_menu_text(model: &crate::agent::ModelChoice) -> (String, String) {
    let Some(version) = model.resolved.as_deref().map(short_model).filter(|v| v.contains(' ')) else {
        return (model.name.clone(), model.description.clone());
    };
    let description = model
        .description
        .strip_prefix(version.as_str())
        .and_then(|rest| rest.strip_prefix(" · "))
        .unwrap_or(&model.description)
        .to_string();
    let family = version.split(' ').next().unwrap_or_default();
    let title = if model.name.split(' ').next().is_some_and(|word| word.eq_ignore_ascii_case(family)) {
        version
    } else if description.contains(&version) {
        model.name.clone()
    } else {
        format!("{} · {version}", model.name)
    };
    (title, description)
}

/// Where a new thread runs.
pub fn default_cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::{
        Backend, MessageNav, MessageStep, Row, Status, ThreadView, command_text, default_cwd, is_shell, message_line,
    };

    #[test]
    fn shell_blocks_give_the_command_as_typed() {
        assert!(is_shell("bash") && is_shell("Shell") && is_shell("zsh") && !is_shell("json") && !is_shell("rust"));
        assert_eq!(command_text("ls -la\n"), "ls -la");
        assert_eq!(command_text("$ cd src\n$ ls\n"), "cd src\nls");
        // A `$` that isn't a prompt on every line stays.
        assert_eq!(command_text("echo $HOME\n"), "echo $HOME");
        assert_eq!(command_text("curl x \\\n  | jq .\n"), "curl x \\\n  | jq .");
    }
    use crate::agent::{AgentEvent, Decision, ScriptedAgent, ScriptedCall, claude};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Entity, ListOffset, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, TestAppContext,
        VisualTestContext, WindowBounds, WindowOptions, bounds, point, px, size,
    };

    fn fixture(name: &str) -> Vec<AgentEvent> {
        let path = format!("{}/tests/fixtures/claude/{name}", env!("CARGO_MANIFEST_DIR"));
        let mut parser = claude::Parser::default();
        claude::read_fixture(std::fs::File::open(path).unwrap()).iter().flat_map(|m| parser.parse(m)).collect()
    }

    /// A thread in a real gpui-kit window, wired to a scripted agent whose calls are logged.
    fn open(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, Entity<ThreadView>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::keymap::init(cx);
        });
        cx.update(|cx| {
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds(point(px(0.), px(0.)), size(px(900.), px(1400.))))),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let mut thread = ThreadView::new(Backend::Scripted(Vec::new()), window, cx);
                    thread.attach_scripted(ScriptedAgent::start(Vec::new()).0);
                    thread
                })
            })
            .expect("open test window")
        })
    }

    #[gpui_kit::test]
    fn questions_approvals_plans_and_finished_turns_ask_for_the_user(cx: &mut TestAppContext) {
        use crate::attention::AttentionKind::{self, *};
        for (fixture_name, first) in
            [("2.1.331-question.jsonl", Question), ("2.1.331-approve.jsonl", Approval), ("2.1.331-plan.jsonl", Plan)]
        {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            let heard: std::rc::Rc<std::cell::RefCell<Vec<(AttentionKind, String)>>> = Default::default();
            let sink = heard.clone();
            let _subscription = cx.update(|_, cx| {
                cx.subscribe(&thread, move |_, event: &super::ThreadNeedsYou, _| {
                    sink.borrow_mut().push((event.kind, event.detail.clone()))
                })
            });
            thread.update(cx, |t, cx| {
                for event in fixture(fixture_name) {
                    t.handle(event, cx);
                }
            });
            let heard = heard.borrow();
            assert_eq!(heard.first().map(|(kind, _)| *kind), Some(first), "{fixture_name}: {heard:?}");
            assert!(heard.iter().all(|(_, detail)| !detail.is_empty() && !detail.contains('\n')), "{heard:?}");
            assert_eq!(heard.last().map(|(kind, _)| *kind), Some(Finished), "{fixture_name}: {heard:?}");
        }

        // A reopened thread replays its transcript without asking again.
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let heard = std::rc::Rc::new(std::cell::Cell::new(0));
        let sink = heard.clone();
        let _subscription =
            cx.update(|_, cx| cx.subscribe(&thread, move |_, _: &super::ThreadNeedsYou, _| sink.set(sink.get() + 1)));
        thread.update(cx, |t, cx| {
            t.replaying = true;
            for event in fixture("2.1.331-question.jsonl") {
                t.handle(event, cx);
            }
            t.replaying = false;
        });
        assert_eq!(heard.get(), 0);
    }

    #[gpui_kit::test]
    fn a_failed_turn_or_a_dead_process_stops_for_the_user_but_a_turn_they_stopped_doesnt(cx: &mut TestAppContext) {
        use crate::attention::AttentionKind::{self, *};
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let heard: std::rc::Rc<std::cell::RefCell<Vec<(AttentionKind, String)>>> = Default::default();
        let sink = heard.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&thread, move |_, event: &super::ThreadNeedsYou, _| {
                sink.borrow_mut().push((event.kind, event.detail.clone()))
            })
        });
        let failed = |error: &str| AgentEvent::TurnFinished {
            cost_usd: None,
            process_total_usd: None,
            duration_ms: None,
            is_error: true,
            error: Some(error.into()),
        };
        let take = || std::mem::take(&mut *heard.borrow_mut());

        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(failed("Usage limit reached"), cx);
        });
        assert_eq!(take(), [(Stopped, "The turn failed: Usage limit reached".to_string())]);

        // Stopped by the user: nothing to tell them.
        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::TextStarted, cx);
            t.interrupt(cx);
            t.handle(failed("Interrupted"), cx);
        });
        assert_eq!(take(), []);

        // The process died in the middle of a turn.
        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::Exited { code: Some(1), stderr: "boom\n".into() }, cx);
        });
        let heard = take();
        assert!(heard.len() == 1 && heard[0].0 == Stopped && heard[0].1.contains("boom"), "{heard:?}");
    }

    fn calls(thread: &Entity<ThreadView>, cx: &mut VisualTestContext) -> Vec<ScriptedCall> {
        thread.read_with(cx, |t, _| t.scripted_log.as_ref().unwrap().lock().unwrap().clone())
    }

    /// Feed the events up to and including the first permission request; return that row.
    fn until_approval(thread: &Entity<ThreadView>, events: Vec<AgentEvent>, cx: &mut VisualTestContext) -> usize {
        thread.update(cx, |t, cx| {
            for event in events {
                let stop = matches!(event, AgentEvent::PermissionRequested(_));
                t.handle(event, cx);
                if stop {
                    break;
                }
            }
        });
        let rows = thread.read_with(cx, |t, _| t.approval_rows());
        assert_eq!(rows.len(), 1);
        rows[0]
    }

    #[gpui_kit::test]
    fn phones_get_cards_when_they_ask_for_them(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ix = until_approval(&thread, fixture("2.1.331-approve.jsonl"), cx);
        thread.update(cx, |t, cx| {
            let plain = t.mobile_rows(false);
            assert!(plain.get("request_card").is_none());
            assert!(plain["rows"].as_array().unwrap().iter().all(|r| r.get("card").is_none()));
            let data = t.mobile_rows(true);
            assert!(!data["request_card"]["parts"].as_array().unwrap().is_empty(), "{data}");
            assert_eq!(data["request_card"]["status"], serde_json::Value::Null);
            let rows = data["rows"].as_array().unwrap();
            assert!(rows.iter().all(|r| r["ix"] != ix), "the open request isn't a row as well");
            assert!(rows.iter().any(|r| r["card"]["status"] == "running"), "{data}");
            t.decide(ix, Decision::Approve, cx);
            let reply = "Done.\n\n---\n\n## 80/20\n\n✅ Result: **Built**.\n🔀 Git: nothing.";
            t.push_text_row(false, reply, cx);
            let data = t.mobile_rows(true);
            assert!(data["request_card"].is_null());
            let rows = data["rows"].as_array().unwrap();
            let asked = rows.iter().find(|r| r["ix"] == ix).unwrap();
            assert_eq!(asked["asked"]["kind"], "approval");
            let last = rows.last().unwrap();
            assert_eq!((&last["text"], &last["summary"]["items"][1]["kind"]), (&"Done.".into(), &"Git".into()));
        });
    }

    #[gpui_kit::test]
    fn mobile_decisions_are_bound_to_the_live_request(cx: &mut TestAppContext) {
        for fixture_name in ["2.1.331-approve.jsonl", "2.1.331-question.jsonl", "2.1.331-plan.jsonl"] {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            let ix = until_approval(&thread, fixture(fixture_name), cx);
            thread.update(cx, |t, cx| {
                let data = t.mobile_rows(false);
                let mut body = serde_json::json!({"choice":"approve","key":"wrong"});
                assert!(t.mobile_action("answer", "", &body, cx).is_err());
                body["key"] = data["pending"]["key"].clone();
                if let Some(qs) = data["request"]["input"]["questions"].as_array() {
                    body["choice"] = "answer".into();
                    for q in qs {
                        body["answers"][q["question"].as_str().unwrap()] = "Other".into();
                    }
                }
                t.mobile_action("answer", "", &body, cx).unwrap();
                assert!(t.mobile_action("answer", "", &body, cx).is_err());
                t.decide(ix, Decision::Approve, cx);
            });
            assert_eq!(responses(&thread, cx).len(), 1);
        }
    }

    /// The rule is the thread's own, so it holds for every agent.
    #[gpui_kit::test]
    fn full_access_approves_requests_but_leaves_questions_to_the_user(cx: &mut TestAppContext) {
        use crate::agent::{AgentKind, PermissionMode};
        let request = |tool: &str| {
            AgentEvent::PermissionRequested(crate::agent::PermissionRequest {
                id: format!("ask-{tool}"),
                tool_name: tool.into(),
                tool_use_id: None,
                description: None,
                input: serde_json::json!({"command": "ls"}),
                suggestions: Vec::new(),
                reason: None,
                no_standing_grant: false,
            })
        };
        for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            thread.update(cx, |t, cx| {
                t.agent_kind = agent;
                t.mode = PermissionMode::FullAccess;
                t.status = Status::Running;
                t.handle(request("Bash"), cx);
                assert!(t.approval_rows().is_empty() && t.status == Status::Running, "{agent:?}");
            });
            let approved = |cx: &mut VisualTestContext| {
                let approve = |c: &ScriptedCall| matches!(c, ScriptedCall::Respond { decision: Decision::Approve, .. });
                calls(&thread, cx).iter().filter(|c| approve(c)).count()
            };
            assert_eq!(approved(cx), 1, "{agent:?}");
            thread.update(cx, |t, cx| {
                for tool in ["AskUserQuestion", "ExitPlanMode", crate::agent::ELICITATION_TOOL] {
                    t.handle(request(tool), cx);
                }
                assert_eq!(t.approval_rows().len(), 3, "{agent:?}");
                t.mode = PermissionMode::Auto;
                t.handle(request("Bash"), cx);
                assert_eq!(t.approval_rows().len(), 4, "other modes still ask");
            });
            assert_eq!(approved(cx), 1, "{agent:?}");
        }
    }

    #[gpui_kit::test]
    fn approve_button_answers_the_request(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ix = until_approval(&thread, fixture("2.1.331-approve.jsonl"), cx);
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::AwaitingApproval);

        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(gpui_kit::SharedString::from(format!("approve-{ix}")), cx);
        });

        let answered: Vec<_> = calls(&thread, cx)
            .into_iter()
            .filter_map(|c| match c {
                ScriptedCall::Respond { decision, .. } => Some(decision),
                _ => None,
            })
            .collect();
        assert_eq!(answered, vec![Decision::Approve]);
        assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Approved"));
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Running);
    }

    #[gpui_kit::test]
    fn an_mcp_servers_form_waits_for_the_user_and_sends_what_they_filled_in(cx: &mut TestAppContext) {
        use crate::attention::AttentionKind;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let heard: std::rc::Rc<std::cell::RefCell<Vec<(AttentionKind, String)>>> = Default::default();
        let sink = heard.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&thread, move |_, event: &super::ThreadNeedsYou, _| {
                sink.borrow_mut().push((event.kind, event.detail.clone()))
            })
        });
        let request = crate::agent::PermissionRequest {
            id: "e1".into(),
            tool_name: crate::agent::ELICITATION_TOOL.into(),
            tool_use_id: None,
            description: Some("Confirm the hours".into()),
            input: serde_json::json!({
                "mcp_server_name": "fieldhook", "message": "Confirm the hours", "mode": "form",
                "requested_schema": { "properties": { "hours": { "type": "integer" } }, "required": ["hours"] }
            }),
            suggestions: Vec::new(),
            reason: None,
            no_standing_grant: true,
        };
        let ix = until_approval(&thread, vec![AgentEvent::PermissionRequested(request)], cx);
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::AwaitingApproval);
        assert_eq!(*heard.borrow(), [(AttentionKind::Input, "fieldhook: Confirm the hours".to_string())]);

        assert_eq!(thread.read_with(cx, |t, _| t.activity_label()).as_deref(), Some("Waiting for your answer"));
        let submit = gpui_kit::SharedString::from(format!("elicit-submit-{ix}"));
        cx.update(|window, cx| {
            window.render_frame(cx);
            window.click(submit.clone(), cx);
        });
        let responded = |cx: &mut VisualTestContext| {
            calls(&thread, cx)
                .into_iter()
                .filter_map(|c| match c {
                    ScriptedCall::Respond { decision, .. } => Some(decision),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(responded(cx).is_empty(), "nothing is sent while a needed field is empty");
        assert_eq!(thread.read_with(cx, |t, _| t.elicitation_error(ix)).as_deref(), Some("hours is needed."));

        cx.update(|window, cx| {
            let hours = thread.read(cx).elicitation_input(ix, 0).expect("the field is made when drawn");
            hours.update(cx, |h, cx| h.set_value("8", window, cx));
            window.render_frame(cx);
            window.click(submit, cx);
        });
        let content = Some(serde_json::json!({ "hours": 8 }));
        assert_eq!(responded(cx), [Decision::Elicit { action: crate::agent::ElicitAction::Accept, content }]);
        assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Submitted"));
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Running);
    }

    #[gpui_kit::test]
    fn decline_sends_the_typed_feedback(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ix = until_approval(&thread, fixture("2.1.331-decline.jsonl"), cx);

        cx.update(|window, cx| {
            window.render_frame(cx);
            let feedback = thread.read(cx).feedback_input(ix).expect("feedback field after render");
            feedback.update(cx, |f, cx| f.set_value("use mktemp instead", window, cx));
            window.click(gpui_kit::SharedString::from(format!("decline-{ix}")), cx);
        });

        let request_id = request_id(&thread, ix, cx);
        assert!(calls(&thread, cx).contains(&ScriptedCall::Respond {
            request_id,
            decision: Decision::Decline { feedback: Some("use mktemp instead".into()) },
        }));
        assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Declined"));
    }

    #[gpui_kit::test]
    fn permission_keys_approve_decline_and_cancel_turn(cx: &mut TestAppContext) {
        use gpui_kit::Focusable as _;

        // Ctrl+Y approves while focus is in the prompt box.
        {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            let ix = until_approval(&thread, fixture("2.1.331-approve.jsonl"), cx);
            cx.update(|window, cx| {
                window.render_frame(cx);
                let focus = thread.read(cx).prompt_focus(cx);
                window.focus(&focus, cx);
            });
            cx.simulate_keystrokes("ctrl-y");
            assert_eq!(responses(&thread, cx), vec![Decision::Approve]);
            assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Approved"));
            assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Running);
        }

        // Ctrl+N declines from the feedback field with its text and returns focus to the prompt.
        {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            let ix = until_approval(&thread, fixture("2.1.331-decline.jsonl"), cx);
            cx.update(|window, cx| {
                window.render_frame(cx);
                let feedback = thread.read(cx).feedback_input(ix).expect("feedback field after render");
                feedback.update(cx, |f, cx| f.set_value("use mktemp instead", window, cx));
                let focus = feedback.focus_handle(cx);
                window.focus(&focus, cx);
            });
            cx.simulate_keystrokes("ctrl-n");
            assert_eq!(responses(&thread, cx), vec![Decision::Decline { feedback: Some("use mktemp instead".into()) }]);
            assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Declined"));
            assert!(
                cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window)),
                "focus returns to the prompt after answering from the feedback field"
            );
        }

        // Escape closes a mention picker first; the next Escape cancels the turn (without also
        // sending a bare Interrupt).
        {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            let ix = until_approval(&thread, fixture("2.1.331-approve.jsonl"), cx);
            type_into_prompt(&thread, "@cargo", cx);
            assert!(thread.read_with(cx, |t, _| t.mention.is_some()));
            cx.simulate_keystrokes("escape");
            assert!(thread.read_with(cx, |t, _| t.mention.is_none()), "first Escape closes the picker");
            assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)), None);

            cx.simulate_keystrokes("escape");
            assert_eq!(responses(&thread, cx), vec![Decision::Cancel]);
            assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Cancelled the turn"));
            assert!(
                calls(&thread, cx).iter().all(|c| !matches!(c, ScriptedCall::Interrupt)),
                "Escape on a pending permission answers Cancel instead of sending a separate Interrupt"
            );
        }

        // Ctrl+Y and Ctrl+N only act on tool permission cards, not plan cards.
        {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            let ix = until_approval(&thread, fixture("2.1.331-plan.jsonl"), cx);
            cx.update(|window, cx| {
                window.render_frame(cx);
                let focus = thread.read(cx).prompt_focus(cx);
                window.focus(&focus, cx);
            });
            cx.simulate_keystrokes("ctrl-y ctrl-n");
            assert!(responses(&thread, cx).is_empty(), "plan cards are not answered by tool permission keys");
            assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)), None);
        }
    }

    /// Draw the thread with the keyboard in its prompt box.
    fn in_prompt(thread: &Entity<ThreadView>, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.render_frame(cx);
            let focus = thread.read(cx).prompt_focus(cx);
            window.focus(&focus, cx);
            window.render_frame(cx);
        });
    }

    #[gpui_kit::test]
    fn a_permission_is_approved_for_the_session_or_given_a_reason_by_key(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ix = until_approval(&thread, fixture("2.1.331-decline.jsonl"), cx);
        in_prompt(&thread, cx);
        cx.simulate_keystrokes("alt-r");
        cx.simulate_input("use mktemp");
        cx.simulate_keystrokes("ctrl-n");
        assert_eq!(responses(&thread, cx), [Decision::Decline { feedback: Some("use mktemp".into()) }]);
        assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Declined"));

        for (no_standing_grant, answer) in [(true, vec![]), (false, vec![Decision::ApproveForSession])] {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            let ix = until_approval(&thread, fixture("2.1.331-approve.jsonl"), cx);
            thread.update(cx, |t, _| {
                let super::Row::Approval(row) = &mut t.rows[ix] else { panic!() };
                row.request.no_standing_grant = no_standing_grant;
            });
            in_prompt(&thread, cx);
            cx.simulate_keystrokes("ctrl-shift-y");
            assert_eq!(responses(&thread, cx), answer, "only when the card offers it");
        }
    }

    #[gpui_kit::test]
    fn a_plan_is_answered_by_keys_of_its_own(cx: &mut TestAppContext) {
        let start = |accept_edits| Decision::StartPlan { accept_edits };
        let keep = Decision::Decline { feedback: Some("fewer steps".into()) };
        for (keys, answer) in [("alt-1", start(true)), ("alt-2", start(false)), ("alt-3", keep)] {
            let (window, thread) = open(cx);
            let cx = &mut VisualTestContext::from_window(window, cx);
            until_approval(&thread, fixture("2.1.331-plan.jsonl"), cx);
            in_prompt(&thread, cx);
            if keys == "alt-3" {
                cx.simulate_keystrokes("alt-r");
                cx.simulate_input("fewer steps");
            }
            cx.simulate_keystrokes(keys);
            assert_eq!(responses(&thread, cx), [answer]);
            assert!(cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window)));
        }
    }

    #[gpui_kit::test]
    fn tool_cards_are_picked_and_used_by_key(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (short, long) = two_terminal_cards(&thread, cx);
        in_prompt(&thread, cx);
        let picked = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.picked_row());
        let open_card = |ix: usize, cx: &mut VisualTestContext| {
            thread.read_with(cx, |t, _| matches!(&t.rows[ix], super::Row::Tool(tool) if tool.expanded))
        };
        cx.simulate_keystrokes("alt-pageup");
        assert_eq!(picked(cx), Some(long), "the last one first");
        assert!(cx.debug_bounds("picked-card-keys").is_some());
        cx.simulate_keystrokes("alt-pageup alt-pageup");
        assert_eq!(picked(cx), Some(short), "and it stops at the first");
        let was = open_card(short, cx);
        cx.simulate_keystrokes("enter");
        assert_eq!(open_card(short, cx), !was);
        cx.simulate_keystrokes("alt-pagedown");
        assert_eq!(picked(cx), Some(long));

        // Ctrl+Enter opens all of the output; Escape closes that, then leaves the card without
        // stopping the agent.
        cx.simulate_keystrokes("ctrl-enter");
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.simulate_keystrokes("escape");
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(picked(cx), Some(long));
        in_prompt(&thread, cx);
        cx.simulate_keystrokes("escape");
        assert_eq!(picked(cx), None);
        assert!(calls(&thread, cx).iter().all(|c| !matches!(c, ScriptedCall::Interrupt)));

        // Typing lets go of the card, so Enter is the prompt's again.
        cx.simulate_keystrokes("alt-pageup");
        cx.simulate_input("hello");
        assert_eq!(picked(cx), None);
        cx.simulate_keystrokes("alt-pageup alt-enter");
        assert_eq!(picked(cx), None);
        assert_eq!(thread.read_with(cx, |t, _| t.quotes.len()), 1);
    }

    fn request_id(thread: &Entity<ThreadView>, ix: usize, cx: &mut VisualTestContext) -> String {
        thread.read_with(cx, |t, _| match &t.rows[ix] {
            super::Row::Approval(row) => row.request.id.clone(),
            _ => panic!("row {ix} is not an approval"),
        })
    }

    #[gpui_kit::test]
    fn enter_sends_the_prompt_and_shift_enter_does_not(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| {
            window.render_frame(cx);
            let focus = thread.read(cx).prompt_focus(cx);
            window.focus(&focus, cx);
            window.input("first line", cx);
            window.press("shift-enter", cx);
            window.input("second line", cx);
        });
        assert!(calls(&thread, cx).iter().all(|c| !matches!(c, ScriptedCall::Prompt(_))), "shift-enter sent");

        cx.update(|window, cx| window.press("enter", cx));
        assert_eq!(calls(&thread, cx), vec![ScriptedCall::Prompt("first line\nsecond line".into())]);
        assert_eq!(thread.read_with(cx, |t, cx| t.prompt.read(cx).value().to_string()), "");
    }

    #[gpui_kit::test]
    fn switching_accounts_hands_the_conversation_to_a_new_session(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.send("What does main.rs do?", cx);
            t.handle(AgentEvent::SessionInfo { session_id: "s1".into(), model: None }, cx);
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::TextDelta("It opens the window.".into()), cx);
            t.handle(
                AgentEvent::TurnFinished {
                    cost_usd: None,
                    process_total_usd: None,
                    duration_ms: None,
                    is_error: false,
                    error: None,
                },
                cx,
            );
            t.set_account("work", "Work", None, cx);
        });
        assert_eq!(thread.read_with(cx, |t, _| t.session_id.clone()), None);
        assert!(thread.read_with(cx, |t, _| t.has_pending_handoff()));

        thread.update(cx, |t, cx| t.send("And store.rs?", cx));
        let prompt = calls(&thread, cx)
            .into_iter()
            .find_map(|c| match c {
                ScriptedCall::Prompt(p) => Some(p),
                _ => None,
            })
            .expect("the new session got a prompt");
        assert!(prompt.starts_with("[Context from TJ"), "{prompt}");
        assert!(prompt.contains("account: Work"));
        assert!(prompt.contains("User: What does main.rs do?"));
        assert!(prompt.contains("Claude: It opens the window."));
        assert!(prompt.ends_with("And store.rs?"));
        assert!(!thread.read_with(cx, |t, _| t.has_pending_handoff()), "the handoff is sent once");
    }

    #[gpui_kit::test]
    fn the_cost_climbs_during_a_turn_and_settles_on_what_it_cost(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let finished = |cost: Option<f64>| AgentEvent::TurnFinished {
            cost_usd: cost,
            process_total_usd: None,
            duration_ms: None,
            is_error: false,
            error: None,
        };
        thread.update(cx, |t, cx| {
            t.send("Look around", cx);
            t.handle(AgentEvent::CostEstimate(0.25), cx);
            t.handle(AgentEvent::CostEstimate(0.5), cx);
            assert_eq!(t.cost(), 0.75, "shown while the agent works");
            t.handle(finished(Some(0.8)), cx);
            assert_eq!((t.cost(), t.cost_estimate), (0.8, 0.0), "Claude Code's figure replaces the estimate");

            t.send("And again", cx);
            t.handle(AgentEvent::CostEstimate(0.25), cx);
            t.handle(finished(None), cx);
            assert_eq!(t.cost(), 1.05, "with no figure, the estimate stands");
            assert_eq!(t.cost_estimate, 0.25, "until a figure comes or the process ends");
        });
    }

    #[gpui_kit::test]
    fn old_transcripts_count_each_turn_once(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        // Saved before the turn's own cost was kept: Claude Code's running total per process,
        // which starts again from zero in a new process.
        let old = |total: f64| super::Record::Event {
            event: serde_json::from_value(serde_json::json!({
                "TurnFinished": { "cost_usd": total, "duration_ms": 1000, "is_error": false, "error": null }
            }))
            .unwrap(),
        };
        thread.update(cx, |t, cx| {
            t.replay(vec![old(1.0), old(1.5), old(2.25), old(0.5), old(0.75)], cx);
            // 1.0 + 0.5 + 0.75, then 0.5 + 0.25 in the next process.
            assert!((t.cost() - 3.0).abs() < 1e-9, "{}", t.cost());
        });
    }

    #[gpui_kit::test]
    fn an_idle_process_is_stopped_only_when_nothing_runs_in_it(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let finished = || AgentEvent::TurnFinished {
            cost_usd: None,
            process_total_usd: None,
            duration_ms: None,
            is_error: false,
            error: None,
        };
        thread.update(cx, |t, cx| {
            // Only a Claude process is stopped; the scripted agent stands in for its session.
            t.backend = Some(Backend::Claude(Default::default()));
            t.send("Look around", cx);
            assert_eq!(t.idle_for(), None, "a turn is running");
            let input = serde_json::json!({ "description": "survey", "run_in_background": true });
            t.handle(AgentEvent::ToolStarted { id: "bg".into(), name: "Agent".into(), input }, cx);
            t.handle(finished(), cx);
            assert_eq!(t.idle_for(), None, "a background subagent still works in the process");
            t.stop_idle_process();
            assert!(t.has_agent(), "so it isn't stopped");

            t.handle(
                AgentEvent::SubagentFinished {
                    tool_use_id: "bg".into(),
                    status: "completed".into(),
                    summary: None,
                    output_file: None,
                },
                cx,
            );
            assert!(t.idle_for().is_some());
            t.stop_idle_process();
            assert!(!t.has_agent());
            assert_eq!(t.idle_for(), None, "nothing left to stop");
        });
    }

    /// A thread with one exchange that has just switched to Work, with the summary still
    /// being written (as for a long conversation on a real account).
    fn switched_and_summarizing(cx: &mut TestAppContext) -> (Entity<ThreadView>, VisualTestContext) {
        let (window, thread) = open(cx);
        let mut cx = VisualTestContext::from_window(window, cx);
        thread.update(&mut cx, |t, cx| {
            t.send("What does main.rs do?", cx);
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::TextDelta("It opens the window.".into()), cx);
            t.handle(
                AgentEvent::TurnFinished {
                    cost_usd: None,
                    process_total_usd: None,
                    duration_ms: None,
                    is_error: false,
                    error: None,
                },
                cx,
            );
            t.set_account("work", "Work", None, cx);
            t.handoff = None;
            t.summarizing = Some(("Personal".into(), "Work".into()));
        });
        (thread, cx)
    }

    fn prompts(thread: &Entity<ThreadView>, cx: &mut VisualTestContext) -> Vec<String> {
        calls(thread, cx)
            .into_iter()
            .filter_map(|c| match c {
                ScriptedCall::Prompt(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    #[gpui_kit::test]
    fn a_session_that_cannot_go_back_is_replaced_and_every_turn_ends(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let setup = super::ThreadSetup {
            transcript: Some(path.clone()),
            session_id: Some("s".into()),
            resume_at: Some("gone".into()),
            ..Default::default()
        };
        let (window, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let thread =
            cx.update(|window, cx| cx.new(|cx| ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx)));
        thread.update(cx, |t, cx| {
            t.attach_scripted(queueing_agent());
            t.send("Go on", cx);
            let stderr = "No message found with message.uuid of: gone\n".into();
            t.handle(AgentEvent::Exited { code: Some(1), stderr }, cx);
            assert!(t.session_id.is_none() && t.resume_at.is_none() && t.has_pending_handoff());

            // /clear: what was said before isn't in the session from then on.
            t.attach_scripted(queueing_agent());
            t.send("/clear", cx);
            t.last_message = Some("before".into());
            t.handle(AgentEvent::ConversationReset, cx);
            assert_eq!(t.last_message, None);
            t.set_account("work", "Work", None, cx);
            assert!(t.turn.is_none());
        });
        let records = crate::store::read_transcript(&path);
        let ends = records.iter().filter(|r| matches!(r, crate::store::Record::TurnEnd { .. })).count();
        let starts = records.iter().filter(|r| matches!(r, crate::store::Record::TurnStart { .. })).count();
        assert_eq!((starts, ends), (2, 2), "{records:?}");
    }

    #[gpui_kit::test]
    fn a_message_sent_during_the_summary_waits_for_it(cx: &mut TestAppContext) {
        let (thread, mut cx) = switched_and_summarizing(cx);
        let cx = &mut cx;
        thread.update(cx, |t, cx| t.send("And store.rs?", cx));
        assert_eq!(prompts(&thread, cx).len(), 1, "only the first message has gone out");
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Running, "it shows as working");

        thread.update(cx, |t, cx| {
            let run = t.handoff_run;
            t.finish_handoff(run, Ok("- main.rs opens the window".into()), cx)
        });
        let sent = prompts(&thread, cx).pop().unwrap();
        assert!(sent.starts_with("[Context from TJ") && sent.contains("account: Work"), "{sent}");
        assert!(sent.contains("Summary:\n- main.rs opens the window"));
        assert!(sent.contains("Newest messages:"));
        assert!(sent.ends_with("My new message follows.]\n\nAnd store.rs?"));
        assert_eq!(sent.matches("And store.rs?").count(), 1, "the new message isn't also in the context");
        assert!(!thread.read_with(cx, |t, _| t.has_pending_handoff()));
    }

    #[gpui_kit::test]
    fn a_failed_summary_falls_back_to_the_conversation(cx: &mut TestAppContext) {
        let (thread, mut cx) = switched_and_summarizing(cx);
        let cx = &mut cx;
        thread.update(cx, |t, cx| {
            let stale = t.handoff_run - 1;
            t.finish_handoff(stale, Ok("from an older switch".into()), cx);
            assert!(t.summarizing.is_some(), "a late summary from an older switch is ignored");
            t.send("And store.rs?", cx);
            let run = t.handoff_run;
            t.finish_handoff(run, Err(anyhow::anyhow!("offline")), cx);
        });
        let sent = prompts(&thread, cx).pop().unwrap();
        assert!(sent.contains("User: What does main.rs do?") && sent.contains("Claude: It opens the window."));
        assert_eq!(sent.matches("And store.rs?").count(), 1);
    }

    #[gpui_kit::test]
    fn stop_cancels_a_message_waiting_for_the_summary(cx: &mut TestAppContext) {
        let (thread, mut cx) = switched_and_summarizing(cx);
        let cx = &mut cx;
        thread.update(cx, |t, cx| {
            t.send("And store.rs?", cx);
            t.interrupt(cx);
            let run = t.handoff_run;
            t.finish_handoff(run, Ok("summary".into()), cx);
        });
        assert_eq!(prompts(&thread, cx).len(), 1, "the stopped message never went out");
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Idle);
        assert!(thread.read_with(cx, |t, _| t.has_pending_handoff()), "the handoff waits for the next message");
    }

    #[gpui_kit::test]
    fn agent_handoff_retries_until_success_and_keeps_attachments(cx: &mut TestAppContext) {
        use crate::agent::AgentKind;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.send("Preserve the old API", cx);
            t.handle(two_questions(), cx);
            assert!(!t.can_transfer());
            t.handle(AgentEvent::Exited { code: Some(1), stderr: "offline".into() }, cx);
            assert!(t.can_transfer());
            t.attach_image(png(8, 6), cx);
        });
        cx.run_until_parked();
        thread.update(cx, |t, cx| {
            t.continue_with(AgentKind::Codex, Default::default(), Backend::Scripted(vec![]), cx);
            assert_eq!(t.attachments.len(), 1);
            t.handle(turn_finished(Some("quota")), cx);
            t.send("Retry", cx);
            t.handle(AgentEvent::SessionInfo { session_id: "target".into(), model: None }, cx);
            t.handle(turn_finished(Some("mode rejected")), cx);
            t.send("Retry again", cx);
            t.handle(turn_finished(None), cx);
            t.send("Next", cx);
        });
        let sent = prompts(&thread, cx);
        assert_eq!(sent.len(), 4);
        assert!(sent[..3].iter().all(|p| p.contains("Preserve the old API")));
        assert_eq!(sent[3], "Next");
        assert!(!calls(&thread, cx).iter().any(|c| matches!(c, ScriptedCall::Images(_))));
    }

    #[gpui_kit::test]
    fn a_switch_without_a_message_is_handed_off_after_a_restart(cx: &mut TestAppContext) {
        let path = std::env::temp_dir().join(format!("tj-handoff-{}.jsonl", crate::store::new_id()));
        let setup = super::ThreadSetup { transcript: Some(path.clone()), ..Default::default() };
        let (window, _thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let first = cx.update(|window, cx| {
            cx.new(|cx| ThreadView::open(setup.clone(), Backend::Scripted(Vec::new()), window, cx))
        });
        first.update(cx, |t, cx| {
            t.attach_scripted(ScriptedAgent::start(Vec::new()).0);
            t.send("What does main.rs do?", cx);
            t.set_account("work", "Work", None, cx);
        });
        let reopened =
            cx.update(|window, cx| cx.new(|cx| ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx)));
        assert!(reopened.read_with(cx, |t, _| t.has_pending_handoff()), "the handoff is prepared again");
        let _ = std::fs::remove_file(path);
    }

    #[gpui_kit::test]
    fn a_saved_transcript_replays_into_the_same_rows(cx: &mut TestAppContext) {
        let path = std::env::temp_dir().join(format!("tj-replay-{}.jsonl", crate::store::new_id()));
        let setup = super::ThreadSetup { transcript: Some(path.clone()), ..Default::default() };
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let first = cx.update(|window, cx| {
            cx.new(|cx| ThreadView::open(setup.clone(), Backend::Scripted(Vec::new()), window, cx))
        });
        first.update(cx, |t, cx| {
            t.attach_scripted(ScriptedAgent::start(Vec::new()).0);
            t.send("Touch a file", cx);
            for event in fixture("2.1.331-approve.jsonl") {
                t.handle(event, cx);
            }
        });
        let ix = first.read_with(cx, |t, _| t.approval_rows()[0]);
        first.update(cx, |t, cx| t.decide(ix, Decision::Approve, cx));
        let _ = thread;

        let second =
            cx.update(|window, cx| cx.new(|cx| ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx)));
        let summary = |t: &ThreadView| (t.rows.len(), t.plain.clone(), t.approval_outcome(ix));
        let (a, b) = (first.read_with(cx, |t, _| summary(t)), second.read_with(cx, |t, _| summary(t)));
        assert_eq!(a, b);
        assert_eq!(b.2.as_deref(), Some("Approved"));
        assert_eq!(second.read_with(cx, |t, _| t.status), Status::Idle);
        let _ = std::fs::remove_file(path);
    }

    /// A thread that ran `echo short` (printing "ok") and `echo long` (printing 300 lines);
    /// returns the two cards' rows.
    fn two_terminal_cards(thread: &Entity<ThreadView>, cx: &mut VisualTestContext) -> (usize, usize) {
        let long: String = (1..=300).map(|i| format!("line {i}\n")).collect();
        thread.update(cx, |t, cx| {
            t.send("Run two commands", cx);
            for (id, name, output) in [("short", "Bash", "ok"), ("long", "exec_command", long.as_str())] {
                let input = serde_json::json!({ "command": format!("echo {id}"), "description": format!("Say {id}") });
                t.handle(AgentEvent::ToolStarted { id: id.into(), name: name.into(), input }, cx);
                t.handle(
                    AgentEvent::ToolFinished {
                        id: id.into(),
                        output: output.to_string(),
                        is_error: false,
                        images: Vec::new(),
                        took_ms: None,
                    },
                    cx,
                );
            }
        });
        cx.update(|window, cx| window.render_frame(cx));
        let rows = thread.read_with(cx, |t, _| t.rows.len());
        (rows - 2, rows - 1)
    }

    #[gpui_kit::test]
    fn a_long_bash_command_reported_as_a_task_keeps_its_output(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.send("Build it", cx);
            let input = serde_json::json!({ "command": "cargo build", "description": "Build the app" });
            t.handle(AgentEvent::ToolStarted { id: "b".into(), name: "Bash".into(), input }, cx);
            // Claude Code reports a command that runs a while as a task, like a subagent.
            let description = "Build the app".to_string();
            t.handle(AgentEvent::SubagentStarted { tool_use_id: "b".into(), description, agent_type: None }, cx);
            let output = "Finished".to_string();
            t.handle(
                AgentEvent::ToolFinished { id: "b".into(), output, is_error: false, images: Vec::new(), took_ms: None },
                cx,
            );
            let summary = Some("Build the app".to_string());
            t.handle(
                AgentEvent::SubagentFinished {
                    tool_use_id: "b".into(),
                    status: "completed".into(),
                    summary,
                    output_file: None,
                },
                cx,
            );
        });
        thread.read_with(cx, |t, _| {
            let Some(Row::Tool(tool)) = t.rows.last() else { panic!("not a tool row") };
            assert!(tool.subagent.is_none());
            assert_eq!(tool.status, crate::tool_card::ToolStatus::Done);
            assert_eq!(tool.output.as_deref(), Some("Finished"));
            assert!(!t.plain.iter().any(|line| line.starts_with("(Subagent")));
        });
    }

    #[gpui_kit::test]
    fn replay_restores_codex_terminal_output_and_duration(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            let event = |event| super::Record::Event { event };
            let command = "/usr/bin/bash -lc 'git status'";
            t.replay(
                vec![
                    event(AgentEvent::ToolStarted {
                        id: "saved".into(),
                        name: "exec_command".into(),
                        input: serde_json::json!({"command":command,"cwd":"/project"}),
                    }),
                    event(AgentEvent::ToolFinished {
                        id: "saved".into(),
                        output: "clean".into(),
                        is_error: false,
                        images: vec![],
                        took_ms: Some(420),
                    }),
                ],
                cx,
            );
            let detail = t.activity_detail("saved").unwrap();
            assert_eq!(detail.command, command);
            assert_eq!(detail.output.as_deref(), Some("clean"));
            assert_eq!(detail.took.unwrap().as_millis(), 420);
            assert!(detail.shell.is_some());
        });
    }

    #[gpui_kit::test]
    fn terminal_cards_fold_and_long_output_opens_in_a_dialog(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (short, long) = two_terminal_cards(&thread, cx);
        let tool = |ix: usize, cx: &mut VisualTestContext| {
            thread.read_with(cx, |t, _| match &t.rows[ix] {
                Row::Tool(tool) => (tool.expanded, tool.shell.as_ref().unwrap().is_cut(), tool.took.is_some()),
                _ => panic!("not a tool row"),
            })
        };
        // Both are timed; only the long one is cut off.
        assert_eq!(tool(short, cx), (true, false, true));
        assert_eq!(tool(long, cx), (true, true, true));

        // Folding preserves the highlighted output and timing for both providers.
        for ix in [short, long] {
            for expanded in [false, true] {
                cx.update(|window, cx| {
                    window.click(gpui_kit::SharedString::from(format!("tool-{ix}")), cx);
                    window.render_frame(cx);
                });
                assert_eq!(tool(ix, cx), (expanded, ix == long, true));
            }
        }
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));

        // "Click to expand" under the cut text opens all of it.
        cx.update(|window, cx| window.click(gpui_kit::SharedString::from(format!("tool-expand-{long}")), cx));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(tool(long, cx).0);
    }

    #[gpui_kit::test]
    fn markdown_files_claude_mentions_open_in_a_dialog(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        // A scripted thread's project is the working directory: the crate, where tests run.
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::TextStarted, cx);
            // Streamed in pieces, the name split across them.
            for piece in ["I updated `READ", "ME.md` and ROADMAP.md, ", "not `gone.md`."] {
                t.handle(AgentEvent::TextDelta(piece.into()), cx);
            }
        });
        let linked = thread.read_with(cx, |t, _| match t.rows.last() {
            Some(Row::Assistant(row)) => row.linked.clone(),
            _ => panic!("an assistant row"),
        });
        assert_eq!(linked, "I updated [`README.md`](<README.md>) and [ROADMAP.md](<ROADMAP.md>), not `gone.md`.");
        let root = default_cwd();
        assert_eq!(
            thread.read_with(cx, |t, _| t.mentioned_markdown()),
            vec![root.join("README.md"), root.join("ROADMAP.md")]
        );

        // The key opens the newest one.
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        thread.update_in(cx, |t, window, cx| t.open_latest_markdown(window, cx));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
    }

    #[gpui_kit::test]
    fn a_reopened_thread_shows_its_unfinished_background_shell_as_gone(cx: &mut TestAppContext) {
        use crate::activity::State;
        let path = std::env::temp_dir().join(format!("tj-replay-{}.jsonl", crate::store::new_id()));
        let setup = super::ThreadSetup { transcript: Some(path.clone()), ..Default::default() };
        let (window, _thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let first = cx.update(|window, cx| {
            cx.new(|cx| ThreadView::open(setup.clone(), Backend::Scripted(Vec::new()), window, cx))
        });
        first.update(cx, |t, cx| {
            t.attach_scripted(ScriptedAgent::start(Vec::new()).0);
            t.send("Watch it", cx);
            for event in fixture("2.1.332-background.jsonl") {
                // Without its notification, as if TJ quit while it ran.
                if !matches!(event, AgentEvent::SubagentFinished { .. }) {
                    t.handle(event, cx);
                }
            }
        });
        let state = |t: &ThreadView| t.activity(true).iter().map(|i| i.state).collect::<Vec<_>>();
        assert_eq!(first.read_with(cx, |t, _| state(t)), [State::Running]);
        let second =
            cx.update(|window, cx| cx.new(|cx| ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx)));
        assert_eq!(second.read_with(cx, |t, _| state(t)), [State::Gone]);
        let _ = std::fs::remove_file(path);
    }

    #[gpui_kit::test]
    fn background_shells_and_subagents_are_listed_and_open_in_a_dialog(cx: &mut TestAppContext) {
        use crate::activity::{Kind, State};
        use gpui_kit::component::WindowExt as _;
        use serde_json::json;
        let dir = std::env::temp_dir().join(format!("tj-activity-thread-{}", crate::store::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("b1.output");
        std::fs::write(&file, "tick 1\n").unwrap();
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let started = |id: &str, name: &str, input: serde_json::Value| AgentEvent::ToolStarted {
            id: id.into(),
            name: name.into(),
            input,
        };
        let finished = |id: &str, output: String| AgentEvent::ToolFinished {
            id: id.into(),
            output,
            is_error: false,
            images: Vec::new(),
            took_ms: Some(40),
        };
        thread.update(cx, |t, cx| {
            t.handle(started("s1", "Bash", json!({ "command": "ls", "description": "List files" })), cx);
            t.handle(finished("s1", "a\nb".into()), cx);
            t.handle(started("r1", "Read", json!({ "file_path": "/x" })), cx);
            t.handle(finished("r1", "x".into()), cx);
            let input = json!({ "command": "./tick.sh", "run_in_background": true });
            t.handle(started("b1", "Bash", input), cx);
            let output = format!(
                "Command running in background with ID: b1. Output is being written to: {}. You will be notified when it completes.",
                file.display()
            );
            t.handle(finished("b1", output), cx);
            let input = json!({ "description": "Survey", "prompt": "Look around", "subagent_type": "Explore" });
            t.handle(started("a1", "Agent", input), cx);
            let description = "Survey".to_string();
            t.handle(AgentEvent::SubagentStarted { tool_use_id: "a1".into(), description, agent_type: None }, cx);
        });
        // The status column lists what runs in the background; ordinary commands stay apart.
        let shape = |items: Vec<crate::activity::Item>| {
            items.into_iter().map(|i| (i.id, i.kind, i.state, i.title, i.note)).collect::<Vec<_>>()
        };
        let (tasks, commands) = thread.read_with(cx, |t, _| (shape(t.activity(true)), shape(t.activity(false))));
        let item = |id: &str, kind, state, title: &str, note: &str| {
            (id.to_string(), kind, state, title.to_string(), Some(note.to_string()))
        };
        assert_eq!(
            tasks,
            [
                item("b1", Kind::Background, State::Running, "./tick.sh", "background"),
                item("a1", Kind::Subagent, State::Running, "Survey", "Explore"),
            ]
        );
        assert_eq!(commands, [item("s1", Kind::Shell, State::Done, "List files", "40ms")], "Read isn't activity");

        // Ctrl+Shift+J's choice: what's running in the background, newest first.
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        thread.update_in(cx, |t, window, cx| t.open_latest_activity(window, cx));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        cx.update(|window, cx| window.close_dialog(cx));

        // The background shell's output is read from its file, and again when it grows.
        let viewer = thread.update_in(cx, |t, window, cx| t.open_activity("b1", window, cx)).expect("a viewer");
        let shown = |cx: &mut VisualTestContext| {
            viewer.read_with(cx, |v, _| (v.position(), v.detail().map(|d| d.item.id.clone()), v.tail_text()))
        };
        assert_eq!(shown(cx), ((0, 2), Some("b1".into()), Some("tick 1".into())));
        std::fs::write(&file, "tick 1\ntick 2\n").unwrap();
        cx.executor().advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(shown(cx).2.as_deref(), Some("tick 1\ntick 2"));

        // It ends when Claude Code says so.
        thread.update(cx, |t, cx| {
            let summary = Some("Background command \"./tick.sh\" completed (exit code 0)".to_string());
            let event = AgentEvent::SubagentFinished {
                tool_use_id: "b1".into(),
                status: "completed".into(),
                summary,
                output_file: Some(file.display().to_string()),
            };
            t.handle(event, cx);
        });
        let detail = viewer.read_with(cx, |v, _| v.detail().cloned()).unwrap();
        assert_eq!(detail.item.state, State::Done);
        assert!(detail.ended.unwrap().contains("exit code 0"));

        // ← and → step through the others, and stop at the ends.
        viewer.update(cx, |v, cx| v.step(1, cx));
        assert_eq!(shown(cx).0, (1, 2));
        let detail = viewer.read_with(cx, |v, _| v.detail().cloned()).unwrap();
        assert_eq!((detail.prompt.as_deref(), detail.agent_type.as_deref()), (Some("Look around"), Some("Explore")));
        viewer.update(cx, |v, cx| v.step(1, cx));
        assert_eq!(shown(cx).0, (1, 2));
        viewer.update(cx, |v, cx| v.step(-2, cx));
        assert_eq!(shown(cx).1.as_deref(), Some("a1"));
        cx.update(|window, cx| window.close_dialog(cx));

        // An ordinary command opens from its card, among the thread's other commands.
        let viewer = thread.update_in(cx, |t, window, cx| t.open_activity("s1", window, cx)).expect("a viewer");
        let position = viewer.read_with(cx, |v, _| (v.position(), v.detail().map(|d| d.item.kind)));
        assert_eq!(position, ((0, 1), Some(Kind::Shell)));
        cx.update(|window, cx| window.close_dialog(cx));

        // A background shell still running when the process ends is marked as gone.
        thread.update(cx, |t, cx| {
            t.handle(started("b2", "Monitor", json!({ "command": "tail -f log" })), cx);
            t.handle(AgentEvent::Exited { code: Some(0), stderr: String::new() }, cx);
        });
        let last = thread.read_with(cx, |t, _| t.activity(true).pop().unwrap());
        assert_eq!((last.id.as_str(), last.kind, last.state), ("b2", Kind::Background, State::Gone));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[gpui_kit::test]
    fn a_background_shell_viewer_can_toggle_between_tail_and_full_output(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let dir = std::env::temp_dir().join(format!("tj-activity-show-all-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let long = dir.join("long.output");
        let empty = dir.join("empty.output");
        let line = "x".repeat(99) + "\n";
        let full = format!(
            "start-marker\n{}end-marker\n",
            line.repeat((crate::activity::TAIL_BYTES as usize / line.len()) + 20)
        );
        std::fs::write(&long, &full).unwrap();
        std::fs::write(&empty, "").unwrap();

        let started = |id: &str, command: &str| AgentEvent::ToolStarted {
            id: id.into(),
            name: "Bash".into(),
            input: serde_json::json!({ "command": command, "run_in_background": true }),
        };
        let launched = |id: &str, path: &std::path::Path| AgentEvent::ToolFinished {
            id: id.into(),
            output: format!("Command running in background. Output is being written to: {}.", path.display()),
            is_error: false,
            images: Vec::new(),
            took_ms: None,
        };
        thread.update(cx, |t, cx| {
            t.send("Run two background commands", cx);
            t.handle(started("b1", "./big-build.sh"), cx);
            t.handle(launched("b1", &long), cx);
            t.handle(started("b2", "./quiet.sh"), cx);
            t.handle(launched("b2", &empty), cx);
        });

        let viewer = thread.update_in(cx, |t, window, cx| t.open_activity("b1", window, cx)).expect("a viewer");
        // Default keeps only the last 256 KB tail.
        let tail = viewer.read_with(cx, |v, _| (v.is_showing_all(), v.tail_text().unwrap()));
        assert!(!tail.0);
        assert!(!tail.1.starts_with("start-marker"));
        assert!(tail.1.ends_with("end-marker"));

        // Toggling loads the entire output file.
        viewer.update(cx, |v, cx| v.toggle_show_all(cx));
        let all = viewer.read_with(cx, |v, _| (v.is_showing_all(), v.tail_text().unwrap()));
        assert!(all.0);
        assert!(all.1.starts_with("start-marker"));
        assert!(all.1.ends_with("end-marker"));

        // Stepping to another entry resets show_all, and an empty file stays empty without error.
        viewer.update(cx, |v, cx| v.step(1, cx));
        let quiet = viewer.read_with(cx, |v, _| (v.is_showing_all(), v.tail_text()));
        assert_eq!(quiet, (false, Some(String::new())));

        // Toggling back on b1 returns to tail mode cleanly.
        viewer.update(cx, |v, cx| v.step(-1, cx));
        viewer.update(cx, |v, cx| v.toggle_show_all(cx));
        assert!(viewer.read_with(cx, |v, _| v.is_showing_all()));
        viewer.update(cx, |v, cx| v.toggle_show_all(cx));
        let back_to_tail = viewer.read_with(cx, |v, _| (v.is_showing_all(), v.tail_text().unwrap()));
        assert!(!back_to_tail.0);
        assert!(!back_to_tail.1.starts_with("start-marker"));
        assert!(back_to_tail.1.ends_with("end-marker"));

        cx.update(|window, cx| window.close_dialog(cx));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[gpui_kit::test]
    fn a_bash_card_with_one_long_wrapping_line_is_cut_off_by_its_height(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        // Two thousand characters on one line: few enough to lay out whole, but they wrap far
        // past the card's height.
        let output = "word ".repeat(400);
        thread.update(cx, |t, cx| {
            t.send("Print a long line", cx);
            let input = serde_json::json!({ "command": "cat one-line.txt", "description": "Print it" });
            t.handle(AgentEvent::ToolStarted { id: "w".into(), name: "Bash".into(), input }, cx);
            let finished =
                AgentEvent::ToolFinished { id: "w".into(), output, is_error: false, images: Vec::new(), took_ms: None };
            t.handle(finished, cx);
        });
        cx.update(|window, cx| window.render_frame(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        let ix = thread.read_with(cx, |t, _| t.rows.len() - 1);
        let cut = thread.read_with(cx, |t, _| match &t.rows[ix] {
            Row::Tool(tool) => tool.shell.as_ref().unwrap().is_cut(),
            _ => panic!("not a tool row"),
        });
        assert!(cut, "the wrapped line is taller than the card");
        cx.update(|window, cx| window.click(gpui_kit::SharedString::from(format!("tool-expand-{ix}")), cx));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
    }

    #[gpui_kit::test]
    fn a_tool_card_is_added_to_the_prompt_and_sent_with_the_question(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let (short, long) = two_terminal_cards(&thread, cx);
        let click = |id: String, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.click(gpui_kit::SharedString::from(id), cx);
                window.render_frame(cx);
            });
        };
        let labels = |cx: &mut VisualTestContext| {
            thread.read_with(cx, |t, _| t.quotes.iter().map(|q| q.label.clone()).collect::<Vec<_>>())
        };

        // The header's button adds the call once, and gives the prompt box the keyboard.
        click(format!("tool-ask-{short}"), cx);
        click(format!("tool-ask-{short}"), cx);
        click(format!("tool-ask-{long}"), cx);
        assert_eq!(labels(cx), ["Terminal · Say short", "Terminal · Say long"]);
        assert!(cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window)));

        // A chip's own button takes it out again.
        cx.update(|window, cx| window.click(("remove-quote", 1usize), cx));
        assert_eq!(labels(cx), ["Terminal · Say short"]);

        // The message names the call before what was typed.
        thread.update(cx, |t, cx| t.handle(turn_finished(None), cx));
        thread.update_in(cx, |t, window, cx| {
            t.prompt.update(cx, |p, cx| p.set_value("Why did it print that?", window, cx));
            t.submit(window, cx);
        });
        let sent = thread.read_with(cx, |t, _| t.plain.last().cloned().unwrap());
        assert_eq!(
            sent,
            "User: About your earlier Terminal call (Say short):\n```\n$ echo short\n```\n\nWhy did it print that?"
        );
        assert!(labels(cx).is_empty());
    }

    #[gpui_kit::test]
    fn a_read_picture_is_saved_beside_the_transcript_and_shown_again(cx: &mut TestAppContext) {
        use base64::Engine as _;
        let path = std::env::temp_dir().join(format!("tj-picture-{}.jsonl", crate::store::new_id()));
        let setup = super::ThreadSetup { transcript: Some(path.clone()), ..Default::default() };
        let (window, _thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let png = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/data/icons/tj-32.png")).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let first = cx.update(|window, cx| {
            cx.new(|cx| ThreadView::open(setup.clone(), Backend::Scripted(Vec::new()), window, cx))
        });
        first.update(cx, |t, cx| {
            let input = serde_json::json!({ "file_path": "/p/icon.png" });
            t.handle(AgentEvent::ToolStarted { id: "1".into(), name: "Read".into(), input }, cx);
            let image = crate::agent::ToolImage { media_type: "image/png".into(), data: data.clone(), file: None };
            t.handle(
                AgentEvent::ToolFinished {
                    id: "1".into(),
                    output: String::new(),
                    is_error: false,
                    images: vec![image],
                    took_ms: None,
                },
                cx,
            );
        });
        cx.update(|window, cx| window.render_frame(cx));

        // The transcript keeps a file name, not the picture.
        let transcript = std::fs::read_to_string(&path).unwrap();
        assert!(!transcript.contains(&data[..40]));
        let files: Vec<_> = std::fs::read_dir(crate::composer::files_dir(&path)).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(files[0].path()).unwrap(), png);

        let second =
            cx.update(|window, cx| cx.new(|cx| ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx)));
        let shown = |t: &ThreadView| match t.rows.last() {
            Some(Row::Tool(tool)) => (tool.images.len(), tool.expanded),
            _ => (0, false),
        };
        assert_eq!(first.read_with(cx, |t, _| shown(t)), (1, true));
        assert_eq!(second.read_with(cx, |t, _| shown(t)), (1, true));
        let _ = std::fs::remove_dir_all(crate::composer::files_dir(&path));
        let _ = std::fs::remove_file(path);
    }

    #[gpui_kit::test]
    fn edited_files_and_recent_requests_are_tracked(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            for prompt in ["one", "two", "three", "four"] {
                t.send(prompt, cx);
                t.handle(turn_finished(None), cx);
            }
            for (id, name, input) in [
                ("1", "Edit", serde_json::json!({ "file_path": "/p/src/a.rs" })),
                ("2", "Write", serde_json::json!({ "file_path": "/p/b.md" })),
                ("3", "Read", serde_json::json!({ "file_path": "/p/c.rs" })),
                ("4", "Bash", serde_json::json!({ "command": "touch d" })),
            ] {
                t.handle(AgentEvent::ToolStarted { id: id.into(), name: name.into(), input }, cx);
            }
        });
        let (touched, requests) = thread.read_with(cx, |t, _| (t.touched.clone(), t.recent_requests(3)));
        assert_eq!(touched, ["/p/src/a.rs", "/p/b.md"].map(String::from).into_iter().collect());
        assert_eq!(requests, vec!["two", "three", "four"]);
        let relative = crate::changes::touched_relative(std::path::Path::new("/p"), &touched);
        assert!(relative.contains("src/a.rs") && relative.contains("b.md"));
    }

    #[gpui_kit::test]
    fn an_applied_overview_sets_the_title_and_survives_a_reopen(cx: &mut TestAppContext) {
        let path = std::env::temp_dir().join(format!("tj-overview-{}.jsonl", crate::store::new_id()));
        let setup = super::ThreadSetup { transcript: Some(path.clone()), ..Default::default() };
        let (window, _thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let first = cx.update(|window, cx| {
            cx.new(|cx| ThreadView::open(setup.clone(), Backend::Scripted(Vec::new()), window, cx))
        });
        let overview = crate::overview::Overview {
            title: Some("Dark mode toggle".into()),
            goal: Some("Ship a dark mode setting".into()),
            tasks: vec![crate::overview::Task { text: "Add toggle".into(), done: true }],
            ..Default::default()
        };
        first.update(cx, |t, cx| {
            t.attach_scripted(ScriptedAgent::start(Vec::new()).0);
            t.send("Add a dark mode toggle", cx);
            let mark = t.plain.len();
            t.apply_overview(overview.clone(), mark, cx);
        });
        assert_eq!(first.read_with(cx, |t, _| t.title.clone()), Some("Dark mode toggle".into()));

        let second =
            cx.update(|window, cx| cx.new(|cx| ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx)));
        assert_eq!(second.read_with(cx, |t, _| t.overview.clone()), overview);
        assert_eq!(second.read_with(cx, |t, _| t.overview_mark), 1);
        let _ = std::fs::remove_file(path);
    }

    #[gpui_kit::test]
    fn claudes_task_list_reaches_the_overview_text(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            let todos = serde_json::json!({ "todos": [
                { "content": "Write parser", "status": "completed" },
                { "content": "Add tests", "status": "in_progress" }
            ]});
            t.handle(AgentEvent::ToolStarted { id: "1".into(), name: "TodoWrite".into(), input: todos }, cx);
        });
        let plain = thread.read_with(cx, |t, _| t.plain.clone());
        assert_eq!(plain, vec!["(Claude updated its task list: [x] Write parser; [ ] Add tests)"]);
    }

    fn first_card(thread: &Entity<ThreadView>, events: Vec<AgentEvent>, cx: &mut VisualTestContext) -> usize {
        let ix = until_approval(thread, events, cx);
        cx.update(|window, cx| window.render_frame(cx));
        ix
    }

    fn responses(thread: &Entity<ThreadView>, cx: &mut VisualTestContext) -> Vec<Decision> {
        calls(thread, cx)
            .into_iter()
            .filter_map(|c| match c {
                ScriptedCall::Respond { decision, .. } => Some(decision),
                _ => None,
            })
            .collect()
    }

    #[gpui_kit::test]
    fn a_lone_question_is_sent_when_an_option_is_clicked(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ix = first_card(&thread, fixture("2.1.331-question.jsonl"), cx);
        cx.update(|window, cx| window.click(gpui_kit::SharedString::from("question-option-0-1"), cx));
        let expected = std::collections::BTreeMap::from([(
            "Which colour do you prefer for a button?".to_string(),
            "Blue".to_string(),
        )]);
        assert_eq!(responses(&thread, cx), vec![Decision::Answer { answers: expected }]);
        assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Answered: Blue"));
        let prompt_focused = cx.update(|window, cx| thread.read(cx).prompt_focus(cx).is_focused(window));
        assert!(prompt_focused, "the prompt box gets the keyboard back");
    }

    fn two_questions() -> AgentEvent {
        AgentEvent::PermissionRequested(crate::agent::PermissionRequest {
            id: "q1".into(),
            tool_name: "AskUserQuestion".into(),
            tool_use_id: None,
            description: None,
            input: serde_json::json!({ "questions": [
                { "question": "Which checks?", "header": "Checks", "multiSelect": true,
                  "options": [{ "label": "Tests", "description": "" }, { "label": "Lint", "description": "" }] },
                { "question": "Which branch?", "header": "Branch", "multiSelect": false,
                  "options": [{ "label": "main", "description": "" }, { "label": "dev", "description": "" }] }
            ]}),
            suggestions: Vec::new(),
            reason: None,
            no_standing_grant: false,
        })
    }

    fn current_question(thread: &Entity<ThreadView>, ix: usize, cx: &mut VisualTestContext) -> usize {
        thread.read_with(cx, |t, _| match &t.rows[ix] {
            super::Row::Approval(super::ApprovalRow { kind: super::ApprovalKind::Question(card), .. }) => card.current,
            _ => panic!("not a question card"),
        })
    }

    fn frame(cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.render_frame(cx));
    }

    #[gpui_kit::test]
    fn questions_are_answered_from_the_keyboard(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ix = first_card(&thread, vec![two_questions()], cx);
        frame(cx);
        thread.update_in(cx, |t, window, cx| t.set_prompt("unsent draft", window, cx));
        // Space ticks options of a multi-select; Enter finishes it and opens the next question.
        cx.simulate_keystrokes("space down space");
        frame(cx);
        cx.simulate_keystrokes("enter");
        frame(cx);
        assert_eq!(current_question(&thread, ix, cx), 1);
        // Down past the options lands in the "Other" field, where typing (spaces included) works.
        cx.simulate_keystrokes("down down");
        frame(cx);
        cx.simulate_input("release 2.0");
        frame(cx);
        assert!(responses(&thread, cx).is_empty(), "nothing is sent while typing");
        cx.simulate_keystrokes("enter");
        frame(cx);
        assert_eq!(current_question(&thread, ix, cx), 2, "both answered: the review step");
        // Back to the first question and forward again, then Enter sends.
        cx.simulate_keystrokes("left");
        frame(cx);
        assert_eq!(current_question(&thread, ix, cx), 1);
        cx.simulate_keystrokes("right");
        frame(cx);
        assert_eq!(current_question(&thread, ix, cx), 2);
        cx.simulate_keystrokes("enter");
        let expected = std::collections::BTreeMap::from([
            ("Which checks?".to_string(), "Tests, Lint".to_string()),
            ("Which branch?".to_string(), "release 2.0".to_string()),
        ]);
        assert_eq!(thread.read_with(cx, |t, cx| t.prompt_text(cx)), "unsent draft");
        assert_eq!(responses(&thread, cx), vec![Decision::Answer { answers: expected }]);
    }

    #[gpui_kit::test]
    fn skipping_question_focuses_next_card(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let AgentEvent::PermissionRequested(mut second) = two_questions() else { unreachable!() };
        second.id = "q2".into();
        first_card(&thread, vec![two_questions()], cx);
        thread.update(cx, |t, cx| t.handle(AgentEvent::PermissionRequested(second), cx));
        frame(cx);
        cx.update(|window, cx| window.click(gpui_kit::SharedString::from("question-skip"), cx));
        frame(cx);
        assert!(cx.update(|window, cx| thread.read(cx).question_focus().unwrap().is_focused(window)));
        assert!(cx.debug_bounds("question-panel").is_some());
    }

    #[gpui_kit::test]
    fn tall_question_panel_stays_below_transcript(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let AgentEvent::PermissionRequested(mut request) = two_questions() else { unreachable!() };
        request.input["questions"][0]["options"] = serde_json::Value::Array(
            (0..40)
                .map(|i| serde_json::json!({"label": format!("Check {i}"), "description": "Run this test"}))
                .collect(),
        );
        first_card(&thread, vec![AgentEvent::PermissionRequested(request)], cx);
        frame(cx);
        let panel = cx.debug_bounds("question-panel").unwrap();
        let transcript = cx.debug_bounds("thread-transcript").unwrap();
        let height = cx.update(|window, _| window.viewport_size().height);
        assert!(panel.size.height <= height * 0.45 + px(1.), "{panel:?} in {height:?}");
        assert!(transcript.bottom() <= panel.origin.y);
        assert!(cx.debug_bounds("panel-option-39").unwrap().bottom() > panel.bottom());
        for _ in 0..39 {
            cx.simulate_keystrokes("down");
        }
        frame(cx);
        frame(cx);
        let last = cx.debug_bounds("panel-option-39").unwrap();
        assert!(last.origin.y >= panel.origin.y && last.bottom() <= panel.bottom(), "{last:?} in {panel:?}");
    }

    #[gpui_kit::test]
    fn a_long_question_wraps_inside_the_panel_and_its_card(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let long = "In a shell, Ctrl+W deletes the previous word and Ctrl+T swaps two characters. ".repeat(4);
        let event = AgentEvent::PermissionRequested(crate::agent::PermissionRequest {
            id: "q1".into(),
            tool_name: "AskUserQuestion".into(),
            tool_use_id: None,
            description: None,
            input: serde_json::json!({ "questions": [
                { "question": long, "header": "Ctrl+T/W", "multiSelect": false,
                  "options": [{ "label": "Shell keeps them", "description": long },
                              { "label": "Tabs take them", "description": "" }] }
            ]}),
            suggestions: Vec::new(),
            reason: None,
            no_standing_grant: false,
        });
        first_card(&thread, vec![event], cx);
        frame(cx);
        let inside = |outer: gpui_kit::Bounds<gpui_kit::Pixels>, inner: gpui_kit::Bounds<gpui_kit::Pixels>| {
            inner.origin.x >= outer.origin.x && inner.right() <= outer.right()
        };
        let panel = cx.debug_bounds("question-panel").expect("the panel is open");
        let transcript = cx.debug_bounds("thread-transcript").unwrap();
        assert!(transcript.bottom() <= panel.origin.y && transcript.size.height > panel.size.height);
        let text = cx.debug_bounds("panel-question").expect("the open question's text");
        assert!(inside(panel, text), "the question wraps inside the panel: {text:?} in {panel:?}");
        assert!(text.size.height > px(30.), "on more than one line: {text:?}");
        let option = cx.debug_bounds("panel-option-0").expect("the first option");
        assert!(inside(panel, option), "the option's description wraps too: {option:?} in {panel:?}");

        assert!(cx.debug_bounds("asked-question").is_none(), "the panel already shows the question");
        cx.simulate_keystrokes("escape");
        frame(cx);
        let card = cx.debug_bounds("asked-card").expect("the card in the conversation");
        let text = cx.debug_bounds("asked-question").expect("the card's question");
        assert!(inside(card, text), "the question wraps inside its card: {text:?} in {card:?}");
    }

    #[gpui_kit::test]
    fn number_keys_pick_and_escape_closes_the_panel_until_it_is_reopened(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ix = first_card(&thread, vec![two_questions()], cx);
        frame(cx);
        cx.simulate_keystrokes("2 enter");
        frame(cx);
        assert_eq!(current_question(&thread, ix, cx), 1);

        // Escape from the "Other" field goes back to the options; from there it closes.
        cx.simulate_keystrokes("up");
        frame(cx);
        cx.simulate_keystrokes("escape");
        frame(cx);
        let panel_open = cx.update(|window, _| window.try_find("question-panel").is_some());
        assert!(panel_open, "the first Escape only leaves the field");
        cx.simulate_keystrokes("escape");
        frame(cx);
        let panel_open = cx.update(|window, _| window.try_find("question-panel").is_some());
        assert!(!panel_open, "the second closes the panel");
        assert!(responses(&thread, cx).is_empty(), "closing doesn't answer");
        assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)), None, "the question still waits");

        // The card in the conversation opens it again, with the answers so far.
        cx.update(|window, cx| window.click(gpui_kit::SharedString::from(format!("answer-{ix}")), cx));
        frame(cx);
        cx.simulate_keystrokes("1");
        frame(cx);
        cx.simulate_keystrokes("enter");
        let expected = std::collections::BTreeMap::from([
            ("Which checks?".to_string(), "Lint".to_string()),
            ("Which branch?".to_string(), "main".to_string()),
        ]);
        assert_eq!(responses(&thread, cx), vec![Decision::Answer { answers: expected }]);
    }

    #[gpui_kit::test]
    fn approving_a_plan_starts_work_and_switches_the_mode(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| t.set_mode(crate::agent::PermissionMode::Plan, cx));
        let ix = first_card(&thread, fixture("2.1.331-plan.jsonl"), cx);
        cx.update(|window, cx| window.click(gpui_kit::SharedString::from(format!("plan-accept-{ix}")), cx));
        assert_eq!(responses(&thread, cx), vec![Decision::StartPlan { accept_edits: true }]);
        assert_eq!(thread.read_with(cx, |t, _| t.mode), crate::agent::PermissionMode::AcceptEdits);
        assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Started, accepting edits"));
        assert!(thread.read_with(cx, |t, _| t.plain.iter().any(|l| l.starts_with("(Claude proposed a plan:"))));
    }

    #[gpui_kit::test]
    fn keeping_a_plan_sends_the_feedback(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let ix = first_card(&thread, fixture("2.1.331-plan.jsonl"), cx);
        cx.update(|window, cx| {
            let feedback = thread.read(cx).feedback_input(ix).unwrap();
            feedback.update(cx, |f, cx| f.set_value("Also add a test", window, cx));
            window.click(gpui_kit::SharedString::from(format!("plan-keep-{ix}")), cx);
        });
        assert_eq!(responses(&thread, cx), vec![Decision::Decline { feedback: Some("Also add a test".into()) }]);
        assert_eq!(thread.read_with(cx, |t, _| t.approval_outcome(ix)).as_deref(), Some("Kept planning"));
    }

    #[gpui_kit::test]
    fn a_background_subagent_stays_working_until_it_reports(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let events = fixture("2.1.331-subagent.jsonl");
        let first_turn_end = events.iter().position(|e| matches!(e, AgentEvent::TurnFinished { .. })).unwrap();
        let agent_row = |t: &ThreadView| {
            t.rows
                .iter()
                .find_map(|r| match r {
                    super::Row::Tool(tool) if tool.name == "Agent" => Some((
                        tool.status,
                        tool.subagent.as_ref().map(|s| (s.finished.clone(), s.log.len(), s.summary.is_some())),
                    )),
                    _ => None,
                })
                .unwrap()
        };

        thread.update(cx, |t, cx| {
            t.send("Count the files", cx);
            for event in events[..=first_turn_end].iter().cloned() {
                t.handle(event, cx);
            }
        });
        let (status, sub) = thread.read_with(cx, |t, _| agent_row(t));
        assert_eq!(status, super::ToolStatus::Running, "the instant 'launched' result doesn't finish the row");
        assert_eq!(sub.as_ref().map(|s| s.0.clone()), Some(None));
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Idle, "the first turn ended");

        assert!(thread.read_with(cx, |t, _| t.activity_label().unwrap().starts_with("Delegating")));
        // Claude's own follow-up turn: the subagent finishes, then Claude reports.
        let mut saw_running = false;
        for event in events[first_turn_end + 1..].iter().cloned() {
            thread.update(cx, |t, cx| t.handle(event, cx));
            saw_running |= thread.read_with(cx, |t, _| t.status) == Status::Running;
        }
        assert!(saw_running, "a turn Claude starts on its own shows as working");
        let (status, sub) = thread.read_with(cx, |t, _| agent_row(t));
        let (finished, log_lines, has_summary) = sub.unwrap();
        assert_eq!(status, super::ToolStatus::Done);
        assert_eq!(finished.as_deref(), Some("completed"));
        assert!(log_lines >= 2, "its tool call and its text are logged");
        assert!(has_summary);
        assert!(thread.read_with(cx, |t, _| t.plain.iter().any(|l| l.starts_with("(Subagent "))));
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Idle);
    }

    #[test]
    fn model_versions_move_from_the_description_to_the_title() {
        use super::model_menu_text;
        use crate::agent::ModelChoice;
        let entry = |value: &str, name: &str, resolved: Option<&str>, description: &str| ModelChoice {
            value: value.into(),
            name: name.into(),
            description: description.into(),
            resolved: resolved.map(str::to_owned),
            efforts: vec![],
        };
        let text = |m: ModelChoice| {
            let (title, description) = model_menu_text(&m);
            (title, description)
        };
        // The Work account's wording.
        assert_eq!(
            text(entry(
                "opus",
                "Opus",
                Some("claude-opus-5-5"),
                "Opus 5.5 · Best for everyday, complex tasks · $4/$20 per Mtok"
            )),
            ("Opus 5.5".into(), "Best for everyday, complex tasks · $4/$20 per Mtok".into())
        );
        assert_eq!(
            text(entry(
                "default",
                "Default (recommended)",
                Some("claude-opus-5-5"),
                "Use the default model (currently Opus 5.5) · $4/$20 per Mtok"
            )),
            ("Default (recommended)".into(), "Use the default model (currently Opus 5.5) · $4/$20 per Mtok".into())
        );
        // A default whose description starts with the version takes it into the title.
        assert_eq!(
            text(entry(
                "default",
                "Default (recommended)",
                Some("claude-opus-5-5"),
                "Opus 5.5 · Best for everyday tasks"
            )),
            ("Default (recommended) · Opus 5.5".into(), "Best for everyday tasks".into())
        );
        // A full id, and an entry claude didn't resolve.
        assert_eq!(
            text(entry("claude-haiku-4-5-20251001", "Haiku 4.5", Some("claude-haiku-4-5-20251001"), "Fastest")),
            ("Haiku 4.5".into(), "Fastest".into())
        );
        assert_eq!(text(entry("opus", "Opus", None, "Opus 5.5 · Best")), ("Opus".into(), "Opus 5.5 · Best".into()));
    }

    #[gpui_kit::test]
    fn picking_a_model_and_effort_reaches_a_running_session(cx: &mut TestAppContext) {
        use crate::agent::ModelChoice;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let model = |value: &str, name: &str, efforts: &[&str]| ModelChoice {
            value: value.into(),
            name: name.into(),
            description: String::new(),
            resolved: None,
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
        };
        thread.update(cx, |t, cx| {
            t.menus.models = vec![
                // Worded like the Work account's list: the label must not come from this text.
                ModelChoice {
                    description: "Use the default model (currently Opus 5.5) · $4/$20 per Mtok".into(),
                    resolved: Some("claude-opus-5-5".into()),
                    ..model("default", "Default (recommended)", &["low", "high"])
                },
                ModelChoice {
                    resolved: Some("claude-sonnet-5-5".into()),
                    ..model("sonnet", "Sonnet", &["low", "high"])
                },
                model("claude-haiku-4-5", "Haiku 4.5", &[]),
            ];
            assert_eq!(t.model_label(), "Opus 5.5", "the default's model name, before a session says otherwise");
            t.set_model_choice(Some("sonnet".into()), cx);
            t.set_effort(Some("high".into()), cx);
            assert_eq!(t.model_label(), "Sonnet 5.5 · High");
            // A model without effort levels drops the effort.
            t.set_model_choice(Some("claude-haiku-4-5".into()), cx);
            assert_eq!(t.effort, None);
            assert_eq!(t.model_label(), "Haiku 4.5");
        });
        let sent: Vec<ScriptedCall> = calls(&thread, cx)
            .into_iter()
            .filter(|c| matches!(c, ScriptedCall::SetModel(_) | ScriptedCall::SetEffort(_)))
            .collect();
        assert_eq!(
            sent,
            vec![
                ScriptedCall::SetModel(Some("sonnet".into())),
                ScriptedCall::SetEffort(Some("high".into())),
                ScriptedCall::SetEffort(None),
                ScriptedCall::SetModel(Some("claude-haiku-4-5".into())),
            ]
        );
    }

    #[gpui_kit::test]
    fn tab_in_the_prompt_keeps_focus(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let focused = cx.update(|window, cx| {
            window.render_frame(cx);
            let focus = thread.read(cx).prompt_focus(cx);
            window.focus(&focus, cx);
            window.press("tab", cx);
            focus.is_focused(window)
        });
        assert!(focused, "Tab moved focus out of the prompt box");
    }

    /// The prompt's growing letters match the field's own layout (font, size, place).
    #[gpui_kit::test]
    fn a_letter_typed_into_the_prompt_grows_in(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|_, cx| crate::caret::init(cx));
        type_into_prompt(&thread, "", cx);
        let prompt = thread.read_with(cx, |t, _| t.prompt.clone());
        prompt.update_in(cx, |p, window, cx| p.set_value("hell", window, cx));
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(cx.update(|_, cx| crate::caret::growing_letters(cx)), 0, "set by the app, not typed");
        cx.simulate_keystrokes("end");
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("o");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(prompt_text(&thread, cx), "hello");
        assert_eq!(cx.update(|_, cx| crate::caret::growing_letters(cx)), 1, "the o grows in");
        cx.simulate_keystrokes("backspace");
        cx.update(|window, cx| window.render_frame(cx));
        assert_eq!(cx.update(|_, cx| crate::caret::growing_letters(cx)), 0, "and stops when it's deleted");
    }

    /// Focus the prompt box and type into it.
    fn type_into_prompt(thread: &Entity<ThreadView>, text: &str, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            window.render_frame(cx);
            let focus = thread.read(cx).prompt_focus(cx);
            window.focus(&focus, cx);
        });
        cx.simulate_input(text);
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
    }

    fn prompt_text(thread: &Entity<ThreadView>, cx: &mut VisualTestContext) -> String {
        thread.read_with(cx, |t, cx| t.prompt.read(cx).value().to_string())
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbImage::from_pixel(w, h, image::Rgb([200, 80, 40]))
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    #[gpui_kit::test]
    fn at_opens_a_file_picker_and_enter_picks_instead_of_sending(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        // Tests run in the crate, so the picker lists TJ's own files.
        type_into_prompt(&thread, "look at @thread.r", cx);
        let first = thread.read_with(cx, |t, _| t.mention.as_ref().and_then(|m| m.matches.first().cloned()));
        assert_eq!(first.as_deref(), Some("src/thread.rs"));

        cx.simulate_keystrokes("enter");
        assert_eq!(prompt_text(&thread, cx), "look at @src/thread.rs ");
        assert!(thread.read_with(cx, |t, _| t.mention.is_none()), "picking closes the picker");
        assert!(!calls(&thread, cx).iter().any(|c| matches!(c, ScriptedCall::Prompt(_))), "Enter picked, not sent");
        let tokens = thread.read_with(cx, |t, cx| t.prompt.read(cx).tokens().len());
        assert_eq!(tokens, 1, "the mention is one token");

        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("enter");
        assert!(calls(&thread, cx).contains(&ScriptedCall::Prompt("look at @src/thread.rs".into())));
    }

    #[gpui_kit::test]
    fn enter_waits_while_the_first_file_list_loads(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| {
            window.render_frame(cx);
            let focus = thread.read(cx).prompt_focus(cx);
            window.focus(&focus, cx);
        });
        cx.simulate_input("@thread.r");
        // As if Enter came before the background listing finished (tests finish it at once).
        thread.update(cx, |t, _| {
            t.project_files = None;
            t.listing_files = true;
        });
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("enter");
        assert!(!calls(&thread, cx).iter().any(|c| matches!(c, ScriptedCall::Prompt(_))), "nothing was sent");
        assert_eq!(prompt_text(&thread, cx), "@thread.r");
        thread.update(cx, |t, cx| t.list_project_files(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("enter");
        assert_eq!(prompt_text(&thread, cx), "@src/thread.rs ");
    }

    fn commands() -> Vec<crate::agent::SlashCommand> {
        [
            ("compact", "Summarize the conversation", "<instructions>"),
            ("context", "Show context usage", ""),
            ("clear", "Start over", ""),
        ]
        .map(|(name, description, hint)| crate::agent::SlashCommand {
            name: name.into(),
            description: description.into(),
            argument_hint: hint.into(),
        })
        .to_vec()
    }

    #[gpui_kit::test]
    fn a_slash_opens_the_command_picker_and_enter_picks_one(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, _| t.menus.commands = commands());
        type_into_prompt(&thread, "/co", cx);
        let names = thread.read_with(cx, |t, _| {
            t.command_picker.as_ref().map(|p| p.matches.iter().map(|c| c.name.clone()).collect::<Vec<_>>())
        });
        assert_eq!(
            names,
            Some(vec!["compact".to_string(), "context".to_string(), "council-plan".into(), "council-review".into()])
        );

        cx.simulate_keystrokes("down enter");
        assert_eq!(prompt_text(&thread, cx), "/context ");
        assert!(thread.read_with(cx, |t, _| t.command_picker.is_none()), "picking closes the picker");
        assert!(!calls(&thread, cx).iter().any(|c| matches!(c, ScriptedCall::Prompt(_))), "Enter picked, not sent");

        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_keystrokes("enter");
        assert!(
            calls(&thread, cx).contains(&ScriptedCall::Prompt("/context".into())),
            "sent as typed, for Claude to run"
        );
    }

    #[gpui_kit::test]
    fn btw_asks_during_a_turn_and_stays_out_of_the_conversation(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let side = |thread: &Entity<ThreadView>, cx: &mut VisualTestContext| {
            let all = calls(thread, cx);
            all.into_iter()
                .filter_map(|c| if let ScriptedCall::Side(q) = c { Some(q) } else { None })
                .collect::<Vec<_>>()
        };
        type_into_prompt(&thread, "/btw too early?", cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(thread.read_with(cx, |t, _| t.is_fresh() && matches!(t.side_questions()[0].answer, Some(Err(_)))));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();

        thread.update(cx, |t, cx| {
            t.send("Work", cx);
            t.session_id = Some("s".into());
        });
        let rows = thread.read_with(cx, |t, _| (t.rows.len(), t.status));
        thread.update_in(cx, |t, window, cx| t.prompt.update(cx, |p, cx| p.focus(window, cx)));
        type_into_prompt(&thread, "/btw What changed?", cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(side(&thread, cx), ["What changed?"]);
        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::SideAnswer { id: "side-1".into(), answer: Ok("Two files.".into()) }, cx)
        });
        // A follow-up from the dialog knows what was said before.
        cx.run_until_parked();
        cx.update(|window, cx| window.render_frame(cx));
        cx.simulate_input("Which?");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let asked = side(&thread, cx);
        assert!(asked[1].contains("Two files.") && asked[1].ends_with("Which?"), "{asked:?}");
        assert_eq!(thread.read_with(cx, |t, _| (t.rows.len(), t.status)), rows, "nothing joined the conversation");
        assert!(thread.read_with(cx, |t, _| !t.plain.iter().any(|l| format!("{l:?}").contains("Two files"))));

        cx.simulate_keystrokes("alt-a");
        cx.run_until_parked();
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
        let (labels, texts) = thread.read_with(cx, |t, _| t.quote_parts());
        assert_eq!(labels, ["btw: What changed?"]);
        assert!(texts[0].contains("Two files."));
        // The one left over fails when the agent goes.
        thread.update(cx, |t, cx| t.handle(AgentEvent::Exited { code: Some(0), stderr: String::new() }, cx));
        assert!(thread.read_with(cx, |t, _| t.side_questions().iter().all(|q| q.answer.is_some())));
    }

    #[gpui_kit::test]
    fn resume_is_tjs_own_command_and_never_reaches_the_agent(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        // Listed before the agent's, in place of any it has by the same name.
        let mut agent = commands();
        agent.push(crate::agent::SlashCommand {
            name: "resume".into(),
            description: "The agent's own".into(),
            argument_hint: String::new(),
        });
        thread.update(cx, |t, _| t.menus.commands = agent);
        type_into_prompt(&thread, "/re", cx);
        let picked = thread.read_with(cx, |t, _| t.command_picker.as_ref().map(|p| p.matches.clone()));
        let picked = picked.unwrap();
        assert_eq!(picked.iter().filter(|c| c.name == "resume").count(), 1);
        assert_ne!(picked[0].description, "The agent's own");

        type_into_prompt(&thread, "sume", cx);
        cx.simulate_keystrokes("enter");
        assert!(!calls(&thread, cx).iter().any(|c| matches!(c, ScriptedCall::Prompt(_))), "not sent");
        assert_eq!(prompt_text(&thread, cx), "");
        assert!(thread.read_with(cx, |t, _| t.is_fresh()));
    }

    #[gpui_kit::test]
    fn enter_on_a_command_typed_in_full_sends_it(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, _| t.menus.commands = commands());
        type_into_prompt(&thread, "/clear", cx);
        assert!(thread.read_with(cx, |t, _| t.command_picker.is_some()));
        cx.simulate_keystrokes("enter");
        assert!(calls(&thread, cx).contains(&ScriptedCall::Prompt("/clear".into())));
    }

    #[gpui_kit::test]
    fn the_command_picker_is_only_for_the_first_word(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, _| t.menus.commands = commands());
        type_into_prompt(&thread, "/comp", cx);
        cx.simulate_keystrokes("tab");
        assert_eq!(prompt_text(&thread, cx), "/compact ");
        type_into_prompt(&thread, "keep /co", cx);
        assert!(thread.read_with(cx, |t, _| t.command_picker.is_none()), "arguments don't open it");

        // The live session's own list wins over the one read ahead of time.
        thread.update(cx, |t, cx| {
            t.handle(
                AgentEvent::Started {
                    version: None,
                    permission_mode: None,
                    commands: vec![crate::agent::SlashCommand {
                        name: "deploy".into(),
                        description: String::new(),
                        argument_hint: String::new(),
                    }],
                },
                cx,
            );
            assert_eq!(t.commands().len(), 1);
        });
    }

    #[gpui_kit::test]
    fn an_80_20_summary_streams_into_a_card(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::TextStarted, cx);
            let reply = "Fixed the bug.\n\n---\n\n## 80/20\n✅ Result: **Fixed**\n👉 Next:\n1. **Restart TJ**\n";
            // Small pieces, so the heading arrives split across deltas.
            let chars: Vec<char> = reply.chars().collect();
            for piece in chars.chunks(5) {
                t.handle(AgentEvent::TextDelta(piece.iter().collect()), cx);
            }
            let Some(Row::Assistant(row)) = t.rows.last() else { panic!("an assistant row") };
            assert_eq!(row.raw, reply, "the row keeps everything that arrived");
            let (at, card) = row.summary.as_ref().expect("a card");
            assert_eq!(&row.raw[..*at], "Fixed the bug.\n\n");
            assert!(card.at().is_some(), "a live card is stamped with the time it appeared");
        });
    }

    #[gpui_kit::test]
    fn a_replayed_summary_keeps_the_time_it_was_made(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            let text = |text: &str| super::Record::Event { event: AgentEvent::TextDelta(text.into()) };
            t.replay(
                vec![
                    text("Old reply.\n\n## 80/20\n✅ Result: **Done**\n"),
                    super::Record::Event { event: AgentEvent::TextStarted },
                    text("New reply.\n\n## 80/20\n✅ Result: **Done again**\n"),
                    super::Record::SummaryTime { at: 1_790_000_000 },
                ],
                cx,
            );
            let cards: Vec<Option<i64>> = t
                .rows
                .iter()
                .filter_map(|row| match row {
                    Row::Assistant(super::AssistantRow { summary: Some((_, card)), .. }) => Some(card.at()),
                    _ => None,
                })
                .collect();
            assert_eq!(cards, [None, Some(1_790_000_000)], "a card saved without a time shows none");
        });
    }

    #[gpui_kit::test]
    fn an_antigravity_thread_names_its_modes_and_says_when_a_change_applies(cx: &mut TestAppContext) {
        use crate::agent::{AgentKind, PermissionMode, acp::AcpOptions};
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::keymap::init(cx);
        });
        let (window, thread) = cx.update(|cx| {
            gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    // Nothing is started: the scripted agent stands in for agy's session.
                    let mut thread = ThreadView::new(Backend::Acp(AcpOptions::antigravity(default_cwd())), window, cx);
                    thread.attach_scripted(ScriptedAgent::start(Vec::new()).0);
                    thread
                })
            })
            .unwrap()
        });
        let cx = &mut VisualTestContext::from_window(window, cx);
        let notice = |t: &ThreadView| match t.rows.last() {
            Some(Row::Notice(_, text)) => Some(text.to_string()),
            _ => None,
        };
        thread.update(cx, |t, cx| {
            assert_eq!(t.agent_kind, AgentKind::Antigravity);
            // Antigravity's own names, with what each does.
            assert_eq!(t.mode_choice(PermissionMode::Ask).name, "Default");
            assert!(t.modes().iter().all(|m| !m.description.is_empty()));

            // Between turns a change just applies.
            t.set_mode(PermissionMode::AcceptEdits, cx);
            assert_eq!(notice(t), None);

            // During one, Antigravity keeps the turn's mode; the thread says so.
            t.status = Status::Running;
            t.set_mode(PermissionMode::Auto, cx);
            assert_eq!(
                notice(t).as_deref(),
                Some("Antigravity uses Auto from your next message. This turn keeps the mode it started with.")
            );
            // Full access is TJ's own doing, so it starts at once.
            t.set_mode(PermissionMode::FullAccess, cx);
            assert_eq!(notice(t).as_deref(), Some("Full access from now on: TJ approves whatever Antigravity asks."));
        });
        let sent = thread.read_with(cx, |t, _| t.scripted_log.clone().unwrap().lock().unwrap().clone());
        assert!(sent.contains(&ScriptedCall::SetPermissionMode(PermissionMode::Auto)), "the agent is still told");
    }

    #[gpui_kit::test]
    fn a_local_command_shows_what_it_printed_without_a_footer(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            let before = t.rows.len();
            t.handle(
                AgentEvent::CommandOutput { command: "effort".into(), text: "Set effort level to high".into() },
                cx,
            );
            t.handle(AgentEvent::TurnFinished { cost_usd: None, process_total_usd: None, duration_ms: None, is_error: false, error: None }, cx);
            assert_eq!(t.rows.len(), before + 1, "one row, and no footer");
            assert!(matches!(t.rows.last(), Some(Row::Assistant(_))));
            t.handle(AgentEvent::ConversationReset, cx);
            assert!(
                matches!(t.rows.last(), Some(Row::Notice(super::NoticeKind::Info, text)) if text.contains("Context cleared"))
            );
        });
    }

    #[gpui_kit::test]
    fn up_and_down_in_the_prompt_walk_the_sent_messages(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            for prompt in ["first", "second\nline two"] {
                t.send(prompt, cx);
                t.handle(turn_finished(None), cx);
            }
        });
        type_into_prompt(&thread, "draft", cx);
        let caret = |cx: &mut VisualTestContext| thread.read_with(cx, |t, cx| t.prompt.read(cx).cursor());

        cx.simulate_keystrokes("up");
        assert_eq!(prompt_text(&thread, cx), "second\nline two");
        assert_eq!(caret(cx), 0, "going back, the caret starts at the top");
        cx.simulate_keystrokes("up");
        assert_eq!(prompt_text(&thread, cx), "first");
        cx.simulate_keystrokes("up");
        assert_eq!(prompt_text(&thread, cx), "first", "the oldest");
        cx.simulate_keystrokes("down");
        assert_eq!(prompt_text(&thread, cx), "second\nline two");
        assert_eq!(caret(cx), "second\nline two".len(), "going forward, at the end");
        cx.simulate_keystrokes("down");
        assert_eq!(prompt_text(&thread, cx), "draft", "past the newest, the draft comes back");

        // Up in a message of several lines moves up a line before it recalls anything.
        thread.update_in(cx, |t, window, cx| t.prompt.update(cx, |p, cx| p.set_value("", window, cx)));
        type_into_prompt(&thread, "one\ntwo", cx);
        cx.simulate_keystrokes("up");
        assert_eq!(prompt_text(&thread, cx), "one\ntwo");
        cx.simulate_keystrokes("up");
        assert_eq!(prompt_text(&thread, cx), "second\nline two");
    }

    #[test]
    fn the_message_navigator_knows_which_message_is_being_read() {
        // Messages in rows 1, 4 and 9.
        let rows = [1, 4, 9];
        let at = |item_ix: usize, offset: f32| ListOffset { item_ix, offset_in_item: px(offset) };
        let nav = |count, current, previous, next| MessageNav { count, current, previous, next };

        assert_eq!(MessageNav::new(&rows, at(0, 0.), None), nav(3, None, None, Some(0)), "above the first");
        assert_eq!(MessageNav::new(&rows, at(4, 0.), None), nav(3, Some(1), Some(0), Some(2)), "at a message");
        // Partway into the second message's reply, Previous goes back to the second message.
        assert_eq!(MessageNav::new(&rows, at(6, 0.), None), nav(3, Some(1), Some(1), Some(2)));
        assert_eq!(MessageNav::new(&rows, at(4, 12.), None), nav(3, Some(1), Some(1), Some(2)));
        // Right after a jump to the end the top is the row count.
        assert_eq!(MessageNav::new(&rows, at(12, 0.), None), nav(3, Some(2), Some(2), None), "at the end");
        // A picked message holds, even where the top says another (the last can't reach it).
        assert_eq!(MessageNav::new(&rows, at(6, 0.), Some(2)), nav(3, Some(2), Some(1), None));
        assert_eq!(MessageNav::new(&rows, at(6, 0.), Some(0)), nav(3, Some(0), None, Some(1)));
        assert_eq!(MessageNav::new(&[], at(0, 0.), None), nav(0, None, None, None));
        assert_eq!(message_line("  look at\nthis  ", 40), "look at this");
        assert_eq!(message_line("", 40), "Image", "a message of only images");
    }

    #[gpui_kit::test]
    fn the_message_navigator_steps_through_what_the_user_sent(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            for prompt in ["first", "second", "third"] {
                t.send(prompt, cx);
                t.handle(turn_finished(None), cx);
            }
        });
        type_into_prompt(&thread, "", cx);
        let picked = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.message_pin);

        thread.update(cx, |t, cx| t.step_message(MessageStep::First, cx));
        assert_eq!(picked(cx), Some(0));
        cx.simulate_keystrokes("alt-down");
        assert_eq!(picked(cx), Some(1));
        cx.simulate_keystrokes("alt-down alt-down");
        assert_eq!(picked(cx), Some(2), "Next stops at the last message");
        cx.simulate_keystrokes("alt-up");
        assert_eq!(picked(cx), Some(1));
        cx.simulate_keystrokes("alt-home");
        assert_eq!(picked(cx), Some(0));
        cx.simulate_keystrokes("alt-end");
        assert_eq!(picked(cx), Some(2));
        assert!(thread.update(cx, |t, cx| t.reveal_prompt(2, cx)));
        assert_eq!(picked(cx), Some(1), "opening a thread at a message picks it");

        // A click in the transcript (not on the navigator) lets the scroll position decide again.
        cx.update(|window, cx| window.render_frame(cx));
        let spot = point(px(450.), px(40.));
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: spot,
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: spot,
            modifiers: Modifiers::none(),
            click_count: 1,
        });
        assert_eq!(picked(cx), None);

        // Sending goes back to the end.
        thread.update(cx, |t, cx| t.step_message(MessageStep::First, cx));
        thread.update(cx, |t, cx| t.send("fourth", cx));
        assert_eq!(picked(cx), None);
        assert!(thread.read_with(cx, |t, cx| t.scroller.read(cx).is_following_tail()));
    }

    #[gpui_kit::test]
    fn activity_tracks_an_independent_turn_and_quiet_time_never_ends_it(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.agent_kind = crate::agent::AgentKind::Codex;
            t.handle(AgentEvent::TurnStarted, cx);
            assert_eq!(t.status, Status::Running);
            assert_eq!(t.activity_label().as_deref(), Some("Thinking…"));
            t.handle(bash("test"), cx);
            t.last_active -= std::time::Duration::from_secs(134);
            assert_eq!(t.activity_label().as_deref(), Some("Running…"));
            t.handle(finished("test"), cx);
            t.last_active -= std::time::Duration::from_secs(134);
            t.handle(AgentEvent::Usage { windows: vec![], complete: true }, cx);
            assert_eq!(t.activity_label().as_deref(), Some("Waiting for Codex · No activity for 2m 14s…"));
            assert_eq!(t.status, Status::Running);
            t.handle(turn_finished(None), cx);
            assert_eq!(t.status, Status::Idle);
            assert_eq!(t.activity_label(), None);
        });
    }

    #[gpui_kit::test]
    fn the_status_names_the_kind_of_work(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let label = |cx: &mut VisualTestContext| thread.read_with(cx, |t, _| t.activity_label());
        thread.update(cx, |t, cx| t.send("/code-review high", cx));
        assert_eq!(label(cx).as_deref(), Some("Reviewing…"));
        thread.update(cx, |t, cx| {
            t.handle(turn_finished(None), cx);
            t.send("/compact", cx);
        });
        assert_eq!(label(cx).as_deref(), Some("Compacting…"));
        thread.update(cx, |t, cx| {
            t.handle(turn_finished(None), cx);
            t.set_mode(crate::agent::PermissionMode::Plan, cx);
            t.send("How should we split this module?", cx);
        });
        assert_eq!(label(cx).as_deref(), Some("Planning…"));
    }

    #[gpui_kit::test]
    fn cached_transcript_tracks_new_rows_and_activity(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let thinking =
            |t: &ThreadView| t.status == Status::Running && t.status_label().0 == super::ActivityKind::Thinking;
        thread.update(cx, |t, cx| t.send("check", cx));
        cx.update(|window, cx| window.render_frame(cx));
        assert!(thread.read_with(cx, |t, _| thinking(t)));
        assert!(cx.debug_bounds("transcript-row-0").is_some());
        assert!(cx.debug_bounds("transcript-row-1").is_none());

        thread.update(cx, |t, cx| {
            t.handle(
                AgentEvent::ToolStarted {
                    id: "run".into(),
                    name: "exec_command".into(),
                    input: serde_json::json!({"command": "cargo test"}),
                },
                cx,
            );
        });
        cx.update(|window, cx| window.render_frame(cx));
        assert!(!thread.read_with(cx, |t, _| thinking(t)));
        assert!(cx.debug_bounds("transcript-row-1").is_some());
        assert!(cx.debug_bounds("current-activity").is_some());

        thread.update(cx, |t, cx| {
            t.handle(finished("run"), cx);
            t.handle(AgentEvent::TextDelta("Ready".into()), cx);
        });
        cx.update(|window, cx| window.render_frame(cx));
        assert!(thread.read_with(cx, |t, _| thinking(t)));
        assert_eq!(thread.read_with(cx, |t, _| t.activity_label()).as_deref(), Some("Writing…"));
        assert!(cx.debug_bounds("transcript-row-2").is_some());
        assert!(cx.debug_bounds("current-activity").is_some());
    }

    #[gpui_kit::test]
    fn the_spinner_and_message_navigator_share_the_composers_top_strip(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| t.send("first", cx));
        cx.update(|window, cx| window.render_frame(cx));

        let card_running = cx.debug_bounds("composer-card").expect("composer card");
        let spinner = cx.debug_bounds("current-activity").expect("working status");
        let nav = cx.debug_bounds("message-nav").expect("message navigator");
        assert!(spinner.right() < nav.left(), "spinner on the left, navigator on the right");
        assert!(spinner.bottom() > nav.top() && nav.bottom() > spinner.top(), "both share one row");
        assert!(spinner.top() >= card_running.top() && nav.bottom() <= card_running.bottom(), "docked inside the card");
        assert!(card_running.size.height <= px(130.), "compact dock height, got {:?}", card_running.size.height);

        thread.update(cx, |t, cx| {
            t.handle(
                AgentEvent::ToolStarted {
                    id: "long".into(),
                    name: "exec_command".into(),
                    input: serde_json::json!({"command": "cargo test ".repeat(20)}),
                },
                cx,
            );
        });
        cx.update(|window, cx| window.render_frame(cx));
        let label = cx.debug_bounds("current-activity").unwrap();
        let nav = cx.debug_bounds("message-nav").unwrap();
        assert!(label.right() < nav.left(), "a long command leaves room for navigation");
        thread.update(cx, |t, cx| t.handle(finished("long"), cx));

        thread.update(cx, |t, cx| {
            t.handle(
                AgentEvent::TurnFinished {
                    cost_usd: None,
                    process_total_usd: None,
                    duration_ms: None,
                    is_error: false,
                    error: None,
                },
                cx,
            );
        });
        cx.update(|window, cx| window.render_frame(cx));
        let card_idle = cx.debug_bounds("composer-card").expect("composer card when idle");
        assert_eq!(card_idle.size.height, card_running.size.height, "stopping a turn causes no vertical layout jump");
    }

    #[gpui_kit::test]
    fn transcript_row_spacing_matches_the_composers_bottom_padding(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.send("Check the build", cx);
            t.handle(
                AgentEvent::ToolStarted {
                    id: "t1".into(),
                    name: "Read".into(),
                    input: serde_json::json!({ "file_path": "/p/src/main.rs" }),
                },
                cx,
            );
            t.handle(
                AgentEvent::ToolFinished {
                    id: "t1".into(),
                    output: "fn main() {}".into(),
                    is_error: false,
                    images: Vec::new(),
                    took_ms: None,
                },
                cx,
            );
            t.handle(
                AgentEvent::ToolStarted {
                    id: "t2".into(),
                    name: "Read".into(),
                    input: serde_json::json!({ "file_path": "/p/Cargo.toml" }),
                },
                cx,
            );
            t.handle(
                AgentEvent::ToolFinished {
                    id: "t2".into(),
                    output: "[package]".into(),
                    is_error: false,
                    images: Vec::new(),
                    took_ms: None,
                },
                cx,
            );
            t.handle(AgentEvent::TextDelta("All good.\n\n---\n\n## 80/20\n✅ Result: **Ready**.".into()), cx);
            t.handle(
                AgentEvent::TurnFinished {
                    cost_usd: Some(0.01),
                    process_total_usd: None,
                    duration_ms: Some(1200),
                    is_error: false,
                    error: None,
                },
                cx,
            );
        });
        let viewport_height = cx.update(|window, cx| {
            window.render_frame(cx);
            window.viewport_size().height
        });

        let composer = cx.debug_bounds("composer-card").expect("composer card");
        let bottom_padding = viewport_height - composer.bottom();
        assert!(bottom_padding > px(0.), "composer sits above the bottom edge");

        let rows: Vec<_> =
            ["transcript-row-0", "transcript-row-1", "transcript-row-2", "transcript-row-3", "transcript-row-4"]
                .into_iter()
                .map(|id| cx.debug_bounds(id).unwrap_or_else(|| panic!("{id}")))
                .collect();
        assert_eq!(rows[0].top(), bottom_padding, "top inset matches composer bottom padding");
        for pair in rows.windows(2) {
            let gap = pair[1].top() - pair[0].bottom();
            assert_eq!(gap, bottom_padding, "vertical gap between transcript rows matches composer bottom padding");
        }
        let summary = cx.debug_bounds("summary-card").expect("80/20 summary card");
        assert_eq!(summary.bottom(), rows[3].bottom(), "summary card adds no extra outer vertical padding");

        // Fill the viewport so the last row rests right above the composer card.
        thread.update(cx, |t, cx| {
            for n in 0..40 {
                t.handle(
                    AgentEvent::ToolStarted {
                        id: format!("fill-{n}"),
                        name: "Read".into(),
                        input: serde_json::json!({ "file_path": format!("/p/src/f{n}.rs") }),
                    },
                    cx,
                );
            }
        });
        cx.update(|window, cx| window.render_frame(cx));
        let last = cx.debug_bounds("transcript-row-44").expect("last transcript row");
        assert_eq!(
            composer.top() - last.bottom(),
            bottom_padding,
            "gap between last row and composer matches composer bottom padding"
        );
    }

    #[gpui_kit::test]
    fn escape_in_the_prompt_stops_a_working_agent(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        type_into_prompt(&thread, "", cx);
        cx.simulate_keystrokes("escape");
        let interrupts = |cx: &mut VisualTestContext| {
            calls(&thread, cx).into_iter().filter(|c| matches!(c, ScriptedCall::Interrupt)).count()
        };
        assert_eq!(interrupts(cx), 0, "nothing to stop");

        thread.update(cx, |t, cx| t.send("Look around", cx));
        type_into_prompt(&thread, "@cargo", cx);
        assert!(thread.read_with(cx, |t, _| t.mention.is_some()));
        cx.simulate_keystrokes("escape");
        assert_eq!(interrupts(cx), 0, "the first Escape closes the picker");
        cx.simulate_keystrokes("escape");
        assert_eq!(interrupts(cx), 1, "the next one stops the agent");
        assert_eq!(prompt_text(&thread, cx), "@cargo", "and keeps what was typed");
    }

    #[gpui_kit::test]
    fn tab_picks_a_mention_and_escape_closes_the_picker(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        type_into_prompt(&thread, "@cargo", cx);
        cx.simulate_keystrokes("down up tab");
        assert_eq!(prompt_text(&thread, cx), "@Cargo.lock ");

        type_into_prompt(&thread, "and @READ", cx);
        assert!(thread.read_with(cx, |t, _| t.mention.is_some()));
        cx.simulate_keystrokes("escape");
        assert!(thread.read_with(cx, |t, _| t.mention.is_none()));
        assert_eq!(prompt_text(&thread, cx), "@Cargo.lock and @READ", "Escape keeps what was typed");
    }

    #[gpui_kit::test]
    fn a_pasted_image_goes_with_the_next_message_and_survives_a_reopen(cx: &mut TestAppContext) {
        let path = std::env::temp_dir().join(format!("tj-image-{}.jsonl", crate::store::new_id()));
        let setup = super::ThreadSetup { transcript: Some(path.clone()), ..Default::default() };
        let (window, _thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let thread = cx.update(|window, cx| {
            cx.new(|cx| ThreadView::open(setup.clone(), Backend::Scripted(Vec::new()), window, cx))
        });
        thread.update(cx, |t, _| t.attach_scripted(ScriptedAgent::start(Vec::new()).0));
        cx.update(|_, cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem {
                entries: vec![gpui_kit::ClipboardEntry::Image(gpui_kit::Image::from_bytes(
                    gpui_kit::ImageFormat::Png,
                    png(8, 6),
                ))],
            });
        });
        thread.update_in(cx, |t, _, cx| {
            assert!(t.paste_images(cx), "an image-only clipboard is taken");
        });
        cx.run_until_parked();
        assert_eq!(thread.read_with(cx, |t, _| t.attachments.len()), 1);

        thread.update_in(cx, |t, window, cx| t.submit(window, cx));
        assert_eq!(
            calls(&thread, cx),
            vec![ScriptedCall::Images(vec!["image/png".into()]), ScriptedCall::Prompt(String::new())]
        );
        let shown = |t: &ThreadView| match t.rows.last() {
            Some(Row::User(_, _, images)) => images.len(),
            _ => 0,
        };
        assert_eq!(thread.read_with(cx, |t, _| (shown(t), t.attachments.len())), (1, 0));
        assert_eq!(thread.read_with(cx, |t, _| t.title.clone()).as_deref(), Some("Image"));

        let reopened =
            cx.update(|window, cx| cx.new(|cx| ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx)));
        assert_eq!(reopened.read_with(cx, |t, _| shown(t)), 1, "the saved image is shown again");
        let _ = std::fs::remove_dir_all(crate::composer::files_dir(&path));
        let _ = std::fs::remove_file(path);
    }

    /// The rows as short labels, to check what came in which order.
    fn row_labels(t: &ThreadView, _: &gpui_kit::App) -> Vec<String> {
        t.rows
            .iter()
            .map(|row| match row {
                Row::User(_, text, _) => format!("user: {text}"),
                Row::Assistant(_) => "assistant".into(),
                Row::Tool(tool) => format!("tool: {}", tool.name),
                Row::Approval(_) => "approval".into(),
                Row::Notice(_, text) => format!("notice: {text}"),
                Row::Footer(_) => "footer".into(),
            })
            .filter(|label| label != "footer")
            .collect()
    }

    fn queueing_agent() -> ScriptedAgent {
        let mut agent = ScriptedAgent::start(Vec::new()).0;
        agent.queues = true;
        agent
    }

    fn bash(id: &str) -> AgentEvent {
        AgentEvent::ToolStarted {
            id: id.into(),
            name: "Bash".into(),
            input: serde_json::json!({ "command": "cargo test" }),
        }
    }

    fn finished(id: &str) -> AgentEvent {
        AgentEvent::ToolFinished {
            id: id.into(),
            output: "ok".into(),
            is_error: false,
            images: Vec::new(),
            took_ms: None,
        }
    }

    fn turn_finished(error: Option<&str>) -> AgentEvent {
        AgentEvent::TurnFinished {
            cost_usd: Some(0.01),
            process_total_usd: None,
            duration_ms: Some(1000),
            is_error: error.is_some(),
            error: error.map(str::to_owned),
        }
    }

    fn waiting_ids(thread: &Entity<ThreadView>, cx: &mut VisualTestContext) -> Vec<String> {
        thread.read_with(cx, |t, _| t.waiting.iter().map(|w| w.id.clone()).collect())
    }

    #[gpui_kit::test]
    fn a_message_sent_during_a_turn_waits_and_joins_where_the_agent_read_it(cx: &mut TestAppContext) {
        let path = std::env::temp_dir().join(format!("tj-waiting-{}.jsonl", crate::store::new_id()));
        let setup = super::ThreadSetup { transcript: Some(path.clone()), ..Default::default() };
        let (window, _) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let thread = cx.update(|window, cx| {
            cx.new(|cx| ThreadView::open(setup.clone(), Backend::Scripted(Vec::new()), window, cx))
        });
        thread.update(cx, |t, cx| {
            t.attach_scripted(queueing_agent());
            t.send("Run the tests", cx);
            t.handle(bash("t1"), cx);
            t.send("Also run clippy", cx);
        });
        let ids = waiting_ids(&thread, cx);
        assert_eq!(ids.len(), 1, "it waits");
        assert!(calls(&thread, cx).contains(&ScriptedCall::Queued(ids[0].clone(), "Also run clippy".into())));
        assert_eq!(
            thread.read_with(cx, row_labels),
            ["user: Run the tests", "tool: Bash"],
            "and isn't in the conversation yet"
        );

        thread.update(cx, |t, cx| {
            t.handle(finished("t1"), cx);
            t.handle(AgentEvent::MessageTaken { id: ids[0].clone() }, cx);
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::TextDelta("Both pass.".into()), cx);
            t.handle(turn_finished(None), cx);
        });
        let expected = ["user: Run the tests", "tool: Bash", "user: Also run clippy", "assistant"];
        assert_eq!(thread.read_with(cx, row_labels), expected, "it joins where the agent read it");
        assert!(waiting_ids(&thread, cx).is_empty());
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Idle);

        let reopened =
            cx.update(|window, cx| cx.new(|cx| ThreadView::open(setup, Backend::Scripted(Vec::new()), window, cx)));
        assert_eq!(reopened.read_with(cx, row_labels), expected, "and is saved in that order");
        let _ = std::fs::remove_file(path);
    }

    #[gpui_kit::test]
    fn send_now_makes_way_and_the_turn_it_stops_is_no_failure(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let heard: std::rc::Rc<std::cell::RefCell<Vec<crate::attention::AttentionKind>>> = Default::default();
        let sink = heard.clone();
        cx.update(|_, cx| {
            cx.subscribe(&thread, move |_, event: &super::ThreadNeedsYou, _| sink.borrow_mut().push(event.kind))
                .detach()
        });
        thread.update(cx, |t, cx| {
            t.attach_scripted(queueing_agent());
            t.send("Refactor the parser", cx);
            t.handle(bash("t1"), cx);
            t.send("Stop, use the other branch", cx);
        });
        let id = waiting_ids(&thread, cx).remove(0);
        thread.update(cx, |t, cx| t.send_now(&id, cx));
        assert!(calls(&thread, cx).contains(&ScriptedCall::SendNow(id.clone())));
        assert!(thread.read_with(cx, |t, _| t.waiting[0].sending_now));

        // Claude Code stops the turn, then starts one for the message.
        thread.update(cx, |t, cx| {
            t.handle(finished("t1"), cx);
            t.handle(turn_finished(Some("error_during_execution")), cx);
        });
        assert!(heard.borrow().is_empty(), "a turn that made way isn't reported");
        assert!(
            thread.read_with(cx, |t, _| !t.rows.iter().any(|r| matches!(r, Row::Notice(..)))),
            "nor shown as failed"
        );
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Running, "the message is still to be answered");

        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::MessageTaken { id: id.clone() }, cx);
            t.handle(AgentEvent::TextStarted, cx);
            t.handle(AgentEvent::TextDelta("Switching.".into()), cx);
            t.handle(turn_finished(None), cx);
        });
        let expected = ["user: Refactor the parser", "tool: Bash", "user: Stop, use the other branch", "assistant"];
        assert_eq!(thread.read_with(cx, row_labels), expected);
        assert_eq!(*heard.borrow(), [crate::attention::AttentionKind::Finished], "the next turn's end is");
    }

    #[gpui_kit::test]
    fn edit_and_stop_give_waiting_messages_back_to_the_prompt_box(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.attach_scripted(queueing_agent());
            t.send("Write the docs", cx);
            t.send("Mention the flag", cx);
            t.send("And the config file", cx);
        });
        let ids = waiting_ids(&thread, cx);
        assert_eq!(ids.len(), 2);
        // They're drawn above the composer.
        let shown = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.render_frame(cx));
            cx.debug_bounds("waiting-message").is_some()
        };
        assert!(shown(cx));

        // Edit asks Claude Code to let go of it; it comes back when it has.
        thread.update(cx, |t, cx| t.edit_waiting(&ids[0], cx));
        assert!(calls(&thread, cx).contains(&ScriptedCall::Withdraw(ids[0].clone())));
        thread.update(cx, |t, cx| t.handle(AgentEvent::MessageDropped { id: ids[0].clone() }, cx));
        type_into_prompt(&thread, "", cx);
        assert_eq!(prompt_text(&thread, cx), "Mention the flag");

        // Stop takes back the rest, ahead of what's being typed.
        thread.update(cx, |t, cx| t.interrupt(cx));
        let log = calls(&thread, cx);
        let withdraw = log.iter().position(|c| *c == ScriptedCall::Withdraw(ids[1].clone())).expect("withdrawn");
        assert!(withdraw < log.iter().position(|c| *c == ScriptedCall::Interrupt).unwrap(), "before the stop");
        thread.update(cx, |t, cx| {
            t.handle(AgentEvent::MessageDropped { id: ids[1].clone() }, cx);
            t.handle(turn_finished(Some("Interrupted")), cx);
        });
        type_into_prompt(&thread, "", cx);
        assert_eq!(prompt_text(&thread, cx), "And the config file\n\nMention the flag");
        assert!(waiting_ids(&thread, cx).is_empty());
        assert!(!shown(cx));
        assert_eq!(thread.read_with(cx, row_labels)[..1], ["user: Write the docs".to_string()]);
    }

    #[gpui_kit::test]
    fn an_agent_that_cant_hold_messages_gets_them_when_its_turn_ends(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.send("First", cx);
            t.handle(bash("t1"), cx);
            t.send("Second", cx);
            t.send("Third", cx);
        });
        let prompts = |cx: &mut VisualTestContext| {
            calls(&thread, cx)
                .into_iter()
                .filter_map(|c| match c {
                    ScriptedCall::Prompt(text) => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(prompts(cx), ["First"], "the others wait in TJ");
        thread.update(cx, |t, cx| {
            t.handle(finished("t1"), cx);
            t.handle(turn_finished(None), cx);
        });
        assert_eq!(prompts(cx), ["First", "Second"], "one goes out per turn");
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Running);
        thread.update(cx, |t, cx| t.handle(turn_finished(None), cx));
        assert_eq!(prompts(cx), ["First", "Second", "Third"]);
        let expected = ["user: First", "tool: Bash", "user: Second", "user: Third"];
        assert_eq!(thread.read_with(cx, row_labels), expected);
    }

    #[gpui_kit::test]
    fn ctrl_enter_sends_the_oldest_waiting_message_now_and_up_edits_the_newest(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        thread.update(cx, |t, cx| {
            t.attach_scripted(queueing_agent());
            t.send("Work", cx);
            t.send("First", cx);
            t.send("Second", cx);
        });
        let ids = waiting_ids(&thread, cx);
        type_into_prompt(&thread, "", cx);

        cx.simulate_keystrokes("ctrl-enter");
        assert!(calls(&thread, cx).contains(&ScriptedCall::SendNow(ids[0].clone())), "the oldest goes now");
        assert_eq!(prompt_text(&thread, cx), "", "and the prompt box is left alone");

        cx.simulate_keystrokes("up");
        assert!(calls(&thread, cx).contains(&ScriptedCall::Withdraw(ids[1].clone())), "Up takes back the newest");
        thread.update(cx, |t, cx| t.handle(AgentEvent::MessageDropped { id: ids[1].clone() }, cx));
        type_into_prompt(&thread, "", cx);
        assert_eq!(prompt_text(&thread, cx), "Second");

        // Nothing is left to send now or edit: the keys go back to their usual jobs.
        cx.simulate_keystrokes("ctrl-enter");
        let sent_now = calls(&thread, cx).iter().filter(|c| matches!(c, ScriptedCall::SendNow(_))).count();
        assert_eq!(sent_now, 1);
    }

    #[gpui_kit::test]
    fn streamed_text_deltas_coalesce_and_flush_before_other_events(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let notifications = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let count = notifications.clone();
        let _sub = cx.update(|_, cx| cx.observe(&thread, move |_, _| count.set(count.get() + 1)));

        let (tx, rx) = smol::channel::unbounded();
        let weak = thread.downgrade();
        let _pump = cx.spawn(async move |mut cx| super::pump_events(weak, rx, &mut cx).await);

        // First delta flushes immediately; rapid follow-ups coalesce into one flush after STREAM_FLUSH.
        tx.send_blocking(AgentEvent::TextDelta("Hello".into())).unwrap();
        cx.run_until_parked();
        assert_eq!(notifications.get(), 1, "first token arrives with zero delay");

        tx.send_blocking(AgentEvent::TextDelta(" ".into())).unwrap();
        tx.send_blocking(AgentEvent::TextDelta("world".into())).unwrap();
        tx.send_blocking(AgentEvent::TextDelta("!".into())).unwrap();
        cx.run_until_parked();
        assert_eq!(notifications.get(), 1, "burst stays buffered until STREAM_FLUSH");

        cx.executor().advance_clock(super::STREAM_FLUSH);
        cx.run_until_parked();
        assert_eq!(notifications.get(), 2, "entire burst flushed in one update");
        assert_eq!(thread.read_with(cx, |t, _| t.plain.last().cloned().unwrap_or_default()), "Claude: Hello world!");

        // A non-text event flushes buffered text immediately in order without waiting for the timer.
        tx.send_blocking(AgentEvent::TextDelta(" More.".into())).unwrap();
        tx.send_blocking(turn_finished(None)).unwrap();
        cx.run_until_parked();
        assert_eq!(
            thread.read_with(cx, |t, _| t.plain.last().cloned().unwrap_or_default()),
            "Claude: Hello world! More."
        );
        assert_eq!(thread.read_with(cx, |t, _| t.status), Status::Idle);
    }

    #[gpui_kit::test]
    fn overview_refresh_waits_for_manual_request_or_turn_end(cx: &mut TestAppContext) {
        let (_, thread) = open(cx);
        thread.update(cx, |t, cx| {
            t.backend = Some(Backend::Claude(Default::default()));
            // An in-flight overview records follow-up requests without starting a real helper.
            t.overview_busy = true;
            t.push_prompt_row("Investigate", vec![], cx);
            t.handle(AgentEvent::TurnStarted, cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(std::time::Duration::from_secs(125));
        cx.run_until_parked();
        thread.update(cx, |t, cx| {
            let before = t.status_signature();
            let delta = t.plain.clone();
            for (name, input, expected) in [
                ("mcp__tj__overview_update", serde_json::json!({"now":"Inspecting logs"}), "Inspecting logs"),
                (
                    "MCP",
                    serde_json::json!({"server":"tj","tool":"overview_update","arguments":{"now":"Testing fix"}}),
                    "Testing fix",
                ),
            ] {
                t.handle(AgentEvent::ToolStarted { id: name.into(), name: name.into(), input }, cx);
                assert_eq!(t.overview_now(), Some(expected));
                t.handle(
                    AgentEvent::ToolFinished {
                        id: name.into(),
                        output: "Updated".into(),
                        is_error: false,
                        images: vec![],
                        took_ms: None,
                    },
                    cx,
                );
            }
            assert_ne!(before, t.status_signature());
            assert_eq!(t.plain, delta);
            assert!(!t.overview_again, "elapsed time and live updates must not request an overview");
            t.update_overview(cx);
            assert!(!t.overview_again, "nothing new since the agent's update");
            t.plain.push("Claude: Found it.".into());
            t.update_overview(cx);
            assert!(std::mem::take(&mut t.overview_again), "manual refresh");
            t.handle(turn_finished(None), cx);
            assert_eq!(t.overview_now(), None);
            assert!(t.overview_again, "a turn the agent left open gets the helper");
        });
    }

    #[gpui_kit::test]
    fn agent_keeps_the_overview_and_closes_the_turn_without_the_helper(cx: &mut TestAppContext) {
        let (_, thread) = open(cx);
        let call = |t: &mut ThreadView, id: &str, input: serde_json::Value, cx: &mut gpui_kit::Context<ThreadView>| {
            let name = "mcp__tj__overview_update".to_string();
            t.handle(AgentEvent::ToolStarted { id: id.into(), name, input }, cx);
            let (output, is_error, images, took_ms) = ("Updated".into(), false, vec![], None);
            t.handle(AgentEvent::ToolFinished { id: id.into(), output, is_error, images, took_ms }, cx);
        };
        thread.update(cx, |t, cx| {
            t.backend = Some(Backend::Claude(Default::default()));
            t.overview_busy = true;
            t.push_prompt_row("Add dark mode", vec![], cx);
            t.handle(AgentEvent::TurnStarted, cx);
            let tasks = |done: bool| {
                serde_json::json!([{"text":"Add toggle","done":done},{"text":"Run tests","done":false}])
            };
            call(t, "1", serde_json::json!({"title":"Dark mode","goal":"Ship dark mode","tasks":tasks(false),"now":"Adding the toggle"}), cx);
            assert_eq!(t.title.as_deref(), Some("Dark mode"));
            assert!(t.overview_is_live());
            assert_eq!(t.overview.tasks.iter().position(|task| !task.done), Some(0));
            call(t, "2", serde_json::json!({"tasks":tasks(true),"now":"Running tests"}), cx);
            assert_eq!(t.overview.goal.as_deref(), Some("Ship dark mode"));
            assert_eq!(t.overview.tasks.iter().position(|task| !task.done), Some(1), "the current task moved");
            assert_eq!(t.overview_now(), Some("Running tests"));
            call(t, "3", serde_json::json!({"now":"","next":"Review the PR"}), cx);
            t.plain.push("Claude: Done.".into());
            t.handle(turn_finished(None), cx);
            assert!(!t.overview_again, "the agent closed the turn itself");
            assert_eq!(t.overview.next.as_deref(), Some("Review the PR"));
            assert!(t.plain.iter().all(|line| !line.contains("overview_update")));
        });
    }

    #[gpui_kit::test]
    fn overview_activity_only_applies_to_the_running_request(cx: &mut TestAppContext) {
        let (_, thread) = open(cx);
        thread.update(cx, |t, cx| {
            t.push_prompt_row("First", vec![], cx);
            let first = t.plain.len();
            t.push_prompt_row("Second", vec![], cx);
            t.status = Status::Running;
            t.apply_overview(crate::overview::Overview::default(), first, cx);
            assert!(!t.overview_is_live());
            t.apply_overview(crate::overview::Overview::default(), t.plain.len(), cx);
            assert!(t.overview_is_live());
            let running = t.status_signature();
            for status in [Status::AwaitingApproval, Status::Idle] {
                t.status = status;
                assert!(!t.overview_is_live());
                assert_ne!(running, t.status_signature());
            }
        });
    }

    #[gpui_kit::test]
    fn status_signature_ignores_text_deltas_and_tracks_status_changes(cx: &mut TestAppContext) {
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);
        let before = thread.read_with(cx, |t, _| t.status_signature());
        thread.update(cx, |t, cx| t.handle(AgentEvent::TextDelta("Streaming words".into()), cx));
        assert_eq!(
            thread.read_with(cx, |t, _| t.status_signature()),
            before,
            "text-only deltas leave status unchanged"
        );

        thread.update(cx, |t, cx| {
            t.handle(
                AgentEvent::ToolStarted {
                    id: "e1".into(),
                    name: "Edit".into(),
                    input: serde_json::json!({"file_path": "/tmp/a.rs"}),
                },
                cx,
            );
        });
        assert_ne!(thread.read_with(cx, |t, _| t.status_signature()), before, "edited files update status signature");
    }

    #[gpui_kit::test]
    fn user_bubble_text_style_adapts_every_role_to_accent_ink(cx: &mut TestAppContext) {
        use gpui_kit::component::ActiveTheme as _;
        let (window, thread) = open(cx);
        let cx = &mut VisualTestContext::from_window(window, cx);

        // Dark accent with white ink on a dark theme: ink matches page polarity, yet links,
        // selection and code must still derive from `primary_foreground`, never `primary`.
        let dark_accent: gpui_kit::Hsla = gpui_kit::rgb(0x3584e4).into();
        let white: gpui_kit::Hsla = gpui_kit::rgb(0xffffff).into();
        let black: gpui_kit::Hsla = gpui_kit::rgb(0x000000).into();
        cx.update(|_, cx| {
            gpui_kit::component::Theme::update(cx, |theme| {
                theme.primary = dark_accent;
                theme.primary_foreground = white;
                theme.link = dark_accent;
                theme.selection = dark_accent.opacity(0.3);
            });
            let style = super::user_bubble_text_style(cx.theme());
            assert_eq!(style.foreground(), white);
            assert_eq!(style.link(), white);
            assert_eq!(style.selection(), white.opacity(0.25));
            assert_eq!(style.muted_foreground(), white.opacity(0.7));
            assert_eq!(style.code_background(), white.opacity(0.12));
            assert_eq!(style.inline_code().background_color, Some(white.opacity(0.12)));
            assert_eq!(style.border(), white.opacity(0.2));
            assert!(style.is_dark(), "white ink sits on a dark accent fill");
        });

        // Bright accent with black ink: every derived role flips to dark ink too.
        let bright_accent: gpui_kit::Hsla = gpui_kit::rgb(0xe9ad0c).into();
        cx.update(|_, cx| {
            gpui_kit::component::Theme::update(cx, |theme| {
                theme.primary = bright_accent;
                theme.primary_foreground = black;
                theme.link = bright_accent;
                theme.selection = bright_accent.opacity(0.3);
            });
            let style = super::user_bubble_text_style(cx.theme());
            assert_eq!(style.foreground(), black);
            assert_eq!(style.link(), black);
            assert_eq!(style.selection(), black.opacity(0.25));
            assert_eq!(style.muted_foreground(), black.opacity(0.7));
            assert_eq!(style.code_background(), black.opacity(0.12));
            assert!(!style.is_dark(), "black ink sits on a light accent fill");
        });

        // Render a user message with rich Markdown (link, inline code, fenced block) without panicking.
        thread.update(cx, |t, cx| {
            t.send("Check [docs](https://example.com), `foo`, and:\n```rust\nlet x = 1;\n```", cx);
        });
        cx.update(|window, cx| window.render_frame(cx));
    }
}

mod mobile;

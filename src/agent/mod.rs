//! The boundary between TJ's UI and a coding agent.
//!
//! A backend runs one agent session and reports what happens as [`AgentEvent`]s on a
//! channel; the UI drives it through [`AgentSession`]. The backends are Claude Code
//! ([`claude`]) and agents that speak ACP, Codex and Antigravity ([`acp`]); [`ScriptedAgent`]
//! replays canned events for demos and tests.

pub mod acp;
pub mod claude;
pub mod pricing;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Which coding agent runs a thread. Claude, Codex and Antigravity have backends; the others are
/// the agents T3 Code supports, listed so a thread can name one (and show its mark) once TJ
/// grows a backend for it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    #[default]
    Claude,
    Codex,
    OpenCode,
    Cursor,
    Grok,
    Pi,
    Kiro,
    Muse,
    Fx,
    Antigravity,
}

impl AgentKind {
    pub fn supports_usage_refresh(self) -> bool {
        matches!(self, Self::Claude | Self::Antigravity | Self::Codex)
    }

    #[cfg(test)]
    pub const ALL: [AgentKind; 10] = [
        Self::Claude,
        Self::Codex,
        Self::OpenCode,
        Self::Cursor,
        Self::Grok,
        Self::Pi,
        Self::Kiro,
        Self::Muse,
        Self::Fx,
        Self::Antigravity,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::Cursor => "Cursor",
            Self::Grok => "Grok",
            Self::Pi => "Pi",
            Self::Kiro => "Kiro",
            Self::Muse => "Muse Code",
            Self::Fx => "fx",
            Self::Antigravity => "Antigravity",
        }
    }
}

/// How much the agent may do without asking. Mirrors Claude Code's permission modes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, Eq)]
pub enum PermissionMode {
    /// Ask before anything risky.
    #[default]
    Ask,
    /// File edits go through; commands still ask.
    AcceptEdits,
    /// Claude Code's classifier decides what needs asking.
    Auto,
    /// Read-only planning.
    Plan,
    /// Nothing asks: the agent runs in its freest mode, and the thread approves what it still
    /// asks permission for. Questions, plans and requests for input still reach the user.
    FullAccess,
}

impl PermissionMode {
    pub const ALL: [PermissionMode; 5] = [Self::Ask, Self::AcceptEdits, Self::Auto, Self::Plan, Self::FullAccess];

    /// The value Claude Code uses on the command line and in `set_permission_mode`.
    pub fn claude_name(self) -> &'static str {
        match self {
            Self::Ask => "default",
            Self::AcceptEdits => "acceptEdits",
            Self::Auto => "auto",
            Self::Plan => "plan",
            Self::FullAccess => "bypassPermissions",
        }
    }

    pub fn from_claude_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.claude_name() == name)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask",
            Self::AcceptEdits => "Accept edits",
            Self::Auto => "Auto",
            Self::Plan => "Plan",
            Self::FullAccess => "Full access",
        }
    }
}

/// A permission mode as the thread's agent names and explains it, for the mode menu.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModeChoice {
    pub mode: PermissionMode,
    pub name: String,
    /// Empty for Claude's, whose names say enough.
    pub description: String,
}

impl ModeChoice {
    /// An agent's modes before its session has listed them: TJ's own for Claude, the agent's
    /// for the others.
    pub fn defaults(agent: AgentKind) -> Vec<Self> {
        match agent {
            AgentKind::Antigravity => acp::antigravity_modes(),
            AgentKind::Codex => acp::mode_choices(
                &serde_json::json!({"availableModes": [
                    {"id":"read-only","name":"Read only"},
                    {"id":"workspace-write","name":"Workspace write"},
                    {"id":"agent","name":"Auto review"},
                    {"id":"agent-full-access","name":"Full access"}
                ]}),
                agent.label(),
            ),
            _ => PermissionMode::ALL
                .into_iter()
                .map(|mode| Self { mode, name: mode.label().into(), description: String::new() })
                .collect(),
        }
    }
}

/// A picture in a tool's result. Live events carry the bytes; a thread saves them beside its
/// transcript and keeps only the file name, so transcripts stay small.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolImage {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    /// The picture as base64, until it's saved.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data: String,
    /// Its file name in the thread's files folder, once saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// The `tool_name` of a [`PermissionRequest`] that is an MCP server asking the user for input
/// (an elicitation): a form to fill in, or a link to open. Its `input` is the request as the
/// agent sent it. No real tool has this name.
pub const ELICITATION_TOOL: &str = "tj:elicitation";

/// The agent wants to use a tool and is waiting for the user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    /// Correlates the answer; chosen by the agent.
    pub id: String,
    pub tool_name: String,
    pub tool_use_id: Option<String>,
    /// The agent's own one-line description of the call, when it gave one.
    pub description: Option<String>,
    pub input: Value,
    /// Rules the agent suggests saving if the user approves for the session.
    pub suggestions: Vec<Value>,
    /// Why the call needs approval (for example a path outside the project).
    pub reason: Option<String>,
    /// The agent says this call must not get a standing "approve for session" grant.
    pub no_standing_grant: bool,
}

impl PermissionRequest {
    /// Whether it wants something only the user can give (an answer, a go-ahead for a plan, a
    /// filled-in form) rather than leave to run a tool.
    pub fn asks_the_user(&self) -> bool {
        matches!(self.tool_name.as_str(), "AskUserQuestion" | "ExitPlanMode" | ELICITATION_TOOL)
    }
}

/// The user's answer to a [`PermissionRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Decision {
    Approve,
    /// Approve, and stop asking for calls like this until the session ends.
    ApproveForSession,
    /// Refuse; the optional feedback is passed on to the agent.
    Decline {
        feedback: Option<String>,
    },
    /// Refuse and stop the turn.
    Cancel,
    /// Answer an AskUserQuestion: question text -> the chosen label(s) or the user's own words.
    Answer {
        answers: std::collections::BTreeMap<String, String>,
    },
    /// Approve a plan (ExitPlanMode) and start working, accepting edits or asking first.
    StartPlan {
        accept_edits: bool,
    },
    /// Answer an MCP server's request for input: accept (with the form's values, if it had a
    /// form), decline, or cancel (dismiss it without choosing).
    Elicit {
        action: ElicitAction,
        content: Option<Value>,
    },
}

/// How the user answered an MCP server's request for input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElicitAction {
    Accept,
    Decline,
    Cancel,
}

impl ElicitAction {
    /// The name in the MCP protocol.
    pub fn name(self) -> &'static str {
        match self {
            ElicitAction::Accept => "accept",
            ElicitAction::Decline => "decline",
            ElicitAction::Cancel => "cancel",
        }
    }
}

/// A usage limit on the account: a subscription's 5-hour or weekly window, or a spending limit.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    /// `five_hour`, `seven_day`, `spend_monthly` (a spending limit for that period), or the
    /// server's own name for a meter TJ doesn't know, with `:scope` for a scoped one.
    pub id: String,
    /// Fraction used, 0.0 to 1.0.
    pub utilization: f64,
    /// Unix seconds when the window resets.
    pub resets_at: Option<i64>,
    /// The server's reading of it: `normal`, `warning` or `critical`.
    #[serde(default)]
    pub severity: Option<String>,
    /// What a scoped window is for, such as a model ("Fable").
    #[serde(default)]
    pub scope: Option<String>,
    /// For a spending limit: what's been spent and the cap.
    #[serde(default)]
    pub spend: Option<Spend>,
    /// One of the account's own limits although it's scoped to some models (Antigravity's
    /// model groups), so it's always shown, not only near its end like a model's extra limit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub always_shown: bool,
}

/// Money spent against a limit, in the currency's units (dollars, not cents).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Spend {
    pub used: f64,
    /// `None` when there's no cap.
    pub limit: Option<f64>,
    pub currency: String,
}

/// What happened in the session, in order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AgentEvent {
    /// The process is up and has said who it is.
    Started {
        version: Option<String>,
        permission_mode: Option<PermissionMode>,
        /// The slash commands this session accepts (built-ins, custom commands, skills).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        commands: Vec<SlashCommand>,
    },
    /// The session id and model are known. Arrives with every new conversation turn.
    SessionInfo {
        session_id: String,
        model: Option<String>,
    },
    /// The message the agent just finished saying, by its id in the session. It's where the
    /// session can be taken back to; not kept in transcripts.
    MessageId(String),
    /// The model that answered (it changes when the model is switched mid-session).
    ModelInUse(String),
    /// The models this session offers, for the thread's model menu (agents that list them
    /// when a session starts rather than up front).
    Models(Vec<ModelChoice>),
    /// The agent named the conversation.
    Title(String),
    /// The permission modes this session offers, in the agent's own words.
    Modes(Vec<ModeChoice>),
    /// The agent started work independently of a prompt sent by TJ.
    TurnStarted,
    /// A new block of assistant text begins; following deltas belong to it.
    TextStarted,
    TextDelta(String),
    /// What a slash command that runs inside Claude Code (`/context`, `/cost`, `/effort high`)
    /// printed. It isn't streamed and no model wrote it.
    CommandOutput {
        command: String,
        text: String,
    },
    /// `/clear` ran: the agent forgot the conversation and starts a new session.
    ConversationReset,
    /// The conversation was compacted into a summary (`/compact`, or automatically).
    Compacted {
        /// Tokens in the context before compacting.
        pre_tokens: Option<u64>,
        manual: bool,
    },
    /// A tool call, with its complete input.
    ToolStarted {
        id: String,
        name: String,
        input: Value,
    },
    /// ACP can supply a search query or review decision on completion.
    ToolUpdated {
        id: String,
        name: String,
        input: Value,
    },
    ToolFinished {
        id: String,
        output: String,
        is_error: bool,
        /// Pictures the tool returned (Read on an image, an MCP tool's screenshot).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ToolImage>,
        /// How long the call ran, in milliseconds. The thread view measures it; the agent
        /// leaves it empty.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        took_ms: Option<u64>,
    },
    PermissionRequested(PermissionRequest),
    /// The agent no longer needs the answer (for example the turn was interrupted).
    PermissionWithdrawn {
        id: String,
    },
    /// Usage limits on the account. `complete` is true for a full snapshot (replacing what was
    /// saved) and false for a live stream update that only updates the windows it mentions.
    Usage {
        windows: Vec<UsageWindow>,
        complete: bool,
    },
    /// The account's plan, such as `max` or `enterprise`.
    Plan(String),
    /// How full the context is: tokens in the latest request, and the model's window.
    Context {
        tokens: Option<u64>,
        window: Option<u64>,
    },
    /// A subagent (the Agent/Task tool call `tool_use_id`) started working, often in the background.
    SubagentStarted {
        tool_use_id: String,
        description: String,
        agent_type: Option<String>,
    },
    /// What a subagent is doing now, with its running totals.
    SubagentProgress {
        tool_use_id: String,
        description: String,
        tool_uses: Option<u64>,
        tokens: Option<u64>,
    },
    /// A subagent called a tool.
    SubagentTool {
        tool_use_id: String,
        name: String,
        input: Value,
    },
    /// A subagent said something (usually its report).
    SubagentText {
        tool_use_id: String,
        text: String,
    },
    /// A subagent finished; `summary` is its report. Claude Code reports a background shell
    /// the same way, with a line saying how it exited.
    SubagentFinished {
        tool_use_id: String,
        status: String,
        summary: Option<String>,
        /// Where Claude Code kept what the task printed (a background shell's output).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_file: Option<String>,
    },
    /// What a model response just added to the turn's cost, priced from its tokens while the
    /// turn runs. The turn's own cost in [`AgentEvent::TurnFinished`] replaces these.
    CostEstimate(f64),
    TurnFinished {
        /// What this turn cost, in dollars.
        #[serde(rename = "turn_cost_usd", default)]
        cost_usd: Option<f64>,
        /// Transcripts saved before the turn's own cost was kept hold Claude Code's running total
        /// for its process here instead; replay works the turn's cost out from it.
        #[serde(rename = "cost_usd", default, skip_serializing)]
        process_total_usd: Option<f64>,
        duration_ms: Option<u64>,
        is_error: bool,
        error: Option<String>,
    },
    /// The agent took in a message sent with [`AgentSession::queue_message`]: from here on
    /// the conversation answers it. Only sent live, never saved.
    MessageTaken {
        id: String,
    },
    /// The agent let go of a message sent with [`AgentSession::queue_message`] without taking
    /// it in (it was withdrawn, or refused). Only sent live, never saved.
    MessageDropped {
        id: String,
    },
    /// Something went wrong that the user should see; the session may continue.
    Error(String),
    /// The answer to a side question ([`AgentSession::ask_on_the_side`]), or why there's none.
    SideAnswer {
        id: String,
        answer: Result<String, String>,
    },
    /// The process ended. `stderr` holds its last lines.
    Exited {
        code: Option<i32>,
        stderr: String,
    },
}

/// A slash command the agent accepts, as `claude` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlashCommand {
    /// Without the slash: `compact`, `code-review`, `plugin:skill`.
    pub name: String,
    pub description: String,
    /// What goes after the name (`[instructions]`); empty when it takes nothing.
    #[serde(default)]
    pub argument_hint: String,
}

/// A model the agent offers, as `claude` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelChoice {
    /// What to pass to `--model` / `set_model`: an alias (`opus`) or a full id.
    pub value: String,
    pub name: String,
    pub description: String,
    /// The model id the value runs (`claude-opus-5-5`), when `claude` says.
    #[serde(default)]
    pub resolved: Option<String>,
    /// Effort levels the model accepts (`low` ... `max`); empty when it has none.
    pub efforts: Vec<String>,
}

impl ModelChoice {
    /// An agent's menu before any of its sessions has listed its models.
    pub fn unlisted(agent: AgentKind) -> Vec<Self> {
        vec![Self {
            value: "default".into(),
            name: "Default".into(),
            description: format!("{}'s default model. The others show once a session has started.", agent.label()),
            resolved: None,
            efforts: Vec::new(),
        }]
    }

    /// Used until `claude` has listed the real ones (and if it can't).
    pub fn fallback() -> Vec<Self> {
        let effort = ["low", "medium", "high", "xhigh", "max"].map(String::from).to_vec();
        [
            ("default", "Default", "Claude Code's default model"),
            ("opus", "Opus", ""),
            ("sonnet", "Sonnet", ""),
            ("haiku", "Haiku", ""),
        ]
        .into_iter()
        .map(|(value, name, description)| Self {
            value: value.into(),
            name: name.into(),
            description: description.into(),
            resolved: None,
            efforts: effort.clone(),
        })
        .collect()
    }
}

/// An image sent with a prompt.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptImage {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub media_type: String,
    pub data: std::sync::Arc<Vec<u8>>,
}

/// Commands from the UI to a running session.
pub trait AgentSession {
    /// A desktop account switch can move a live session's login to another directory.
    fn account_moved(&self) -> bool {
        false
    }

    /// The next user message: text, and images to go with it.
    fn send_message(&self, text: &str, images: &[PromptImage]) -> anyhow::Result<()>;
    /// Text only (the live tests use it).
    #[cfg(test)]
    fn send_prompt(&self, text: &str) -> anyhow::Result<()> {
        self.send_message(text, &[])
    }
    /// Send a message while a turn runs, for the agent to take in when it's ready (Claude
    /// Code takes it in after the tool calls under way). The agent reports
    /// [`AgentEvent::MessageTaken`] or [`AgentEvent::MessageDropped`] with `id`. `false`: this
    /// agent can't hold messages, so the thread keeps it until the turn ends.
    fn queue_message(&self, _id: &str, _text: &str, _images: &[PromptImage]) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Have the agent take in the queued message `id` now, making way in the running turn
    /// (the terminal's "send now"). `false`: this agent can't, so the thread stops the turn.
    fn send_now(&self, _id: &str) -> anyhow::Result<bool> {
        Ok(false)
    }
    /// Withdraw the queued message `id`. [`AgentEvent::MessageDropped`] says it worked; if the
    /// agent had already taken it in, [`AgentEvent::MessageTaken`] comes instead.
    fn withdraw_message(&self, _id: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn respond(&self, request: &PermissionRequest, decision: Decision) -> anyhow::Result<()>;
    fn interrupt(&self) -> anyhow::Result<()>;
    fn set_permission_mode(&self, mode: PermissionMode) -> anyhow::Result<()>;
    /// Switch model for the rest of the session; `None` goes back to the default.
    fn set_model(&self, model: Option<&str>) -> anyhow::Result<()>;
    /// Change effort for the rest of the session; `None` goes back to the model's default.
    fn set_effort(&self, effort: Option<&str>) -> anyhow::Result<()>;
    /// Ask something about the conversation without adding to it, even during a turn. Returns the
    /// id its [`AgentEvent::SideAnswer`] will have.
    fn ask_on_the_side(&self, _question: &str) -> anyhow::Result<String> {
        anyhow::bail!("Side questions work with Claude only.")
    }
    /// Ask again for the account's usage limits; they arrive as [`AgentEvent::Usage`].
    fn request_usage(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// An agent that plays back a fixed list of events and records what the UI sends it.
/// Used by `--demo` and by UI tests; it never runs a model.
pub struct ScriptedAgent {
    pub log: Arc<Mutex<Vec<ScriptedCall>>>,
    /// Holds messages sent during a turn as Claude Code does, instead of leaving them to the
    /// thread. The test then plays [`AgentEvent::MessageTaken`] itself.
    pub queues: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ScriptedCall {
    Prompt(String),
    /// A message sent during a turn, with its id.
    Queued(String, String),
    SendNow(String),
    Withdraw(String),
    /// The media types of images sent with the next prompt.
    Images(Vec<String>),
    Respond {
        request_id: String,
        decision: Decision,
    },
    Interrupt,
    SetPermissionMode(PermissionMode),
    SetModel(Option<String>),
    SetEffort(Option<String>),
    Side(String),
}

impl ScriptedAgent {
    /// Start playing `events`, each after its delay, on a background thread.
    pub fn start(events: Vec<(Duration, AgentEvent)>) -> (Self, smol::channel::Receiver<AgentEvent>) {
        let (tx, rx) = smol::channel::unbounded();
        std::thread::spawn(move || {
            for (delay, event) in events {
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                if tx.send_blocking(event).is_err() {
                    break;
                }
            }
        });
        (Self { log: Arc::default(), queues: false }, rx)
    }

    fn record(&self, call: ScriptedCall) -> anyhow::Result<()> {
        self.log.lock().unwrap().push(call);
        Ok(())
    }
}

impl AgentSession for ScriptedAgent {
    fn send_message(&self, text: &str, images: &[PromptImage]) -> anyhow::Result<()> {
        if !images.is_empty() {
            self.record(ScriptedCall::Images(images.iter().map(|i| i.media_type.clone()).collect()))?;
        }
        self.record(ScriptedCall::Prompt(text.to_string()))
    }
    fn queue_message(&self, id: &str, text: &str, _images: &[PromptImage]) -> anyhow::Result<bool> {
        if self.queues {
            self.record(ScriptedCall::Queued(id.to_string(), text.to_string()))?;
        }
        Ok(self.queues)
    }
    fn send_now(&self, id: &str) -> anyhow::Result<bool> {
        if self.queues {
            self.record(ScriptedCall::SendNow(id.to_string()))?;
        }
        Ok(self.queues)
    }
    fn withdraw_message(&self, id: &str) -> anyhow::Result<()> {
        self.record(ScriptedCall::Withdraw(id.to_string()))
    }
    fn respond(&self, request: &PermissionRequest, decision: Decision) -> anyhow::Result<()> {
        self.record(ScriptedCall::Respond { request_id: request.id.clone(), decision })
    }
    fn interrupt(&self) -> anyhow::Result<()> {
        self.record(ScriptedCall::Interrupt)
    }
    fn set_permission_mode(&self, mode: PermissionMode) -> anyhow::Result<()> {
        self.record(ScriptedCall::SetPermissionMode(mode))
    }
    fn set_model(&self, model: Option<&str>) -> anyhow::Result<()> {
        self.record(ScriptedCall::SetModel(model.map(str::to_owned)))
    }
    fn set_effort(&self, effort: Option<&str>) -> anyhow::Result<()> {
        self.record(ScriptedCall::SetEffort(effort.map(str::to_owned)))
    }
    fn ask_on_the_side(&self, question: &str) -> anyhow::Result<String> {
        self.record(ScriptedCall::Side(question.to_string()))?;
        let asked = self.log.lock().unwrap().iter().filter(|c| matches!(c, ScriptedCall::Side(_))).count();
        Ok(format!("side-{asked}"))
    }
}

//! ACP backend: runs an agent that speaks the Agent Client Protocol (JSON-RPC 2.0, one message
//! per line on its stdio) and turns what it says into [`AgentEvent`]s.
//!
//! Antigravity (`agy acp`) is the agent this was written and recorded against
//! (`tests/fixtures/antigravity/`). ACP itself is documented (agentclientprotocol.com), but its
//! tool calls are loosely typed, so Antigravity's tools are mapped onto the names and inputs of
//! Claude Code's (`run_command` is `Bash`, `edit_file` is `Edit`): the thread's tool cards,
//! activity log and PR tracking then work unchanged. Unknown messages are skipped.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::Context as _;
use serde_json::{Value, json};

use super::{
    AgentEvent, AgentKind, AgentSession, Decision, ELICITATION_TOOL, ElicitAction, ModeChoice, ModelChoice,
    PermissionMode, PermissionRequest, PromptImage, SlashCommand, UsageWindow, claude::NotesServer,
};

/// The `agy` version the protocol handling was written and recorded against.
pub const TESTED_VERSION: &str = "1.5.20";

const PROTOCOL_VERSION: u64 = 1;
const STDERR_LINES_KEPT: usize = 40;
/// How long starting a session may take before TJ gives up on it.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);

/// How to start a session.
#[derive(Clone, Debug)]
pub struct AcpOptions {
    pub agent: AgentKind,
    pub binary: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// A value from the agent's model list; the agent's own choice when `None`.
    pub model: Option<String>,
    /// A thinking level the model offers; the agent's own when `None`.
    pub effort: Option<String>,
    pub permission_mode: PermissionMode,
    /// Continue an earlier conversation.
    pub resume: Option<String>,
    /// Also ask for an 80/20 summary at the end of finished work.
    pub eighty_twenty: bool,
    /// Give the session TJ's notes server.
    pub notes: Option<Box<NotesServer>>,
}

impl AcpOptions {
    fn command(&self, path: &std::ffi::OsStr, codex_path: Option<&std::ffi::OsStr>) -> Command {
        let mut command = Command::new(&self.binary);
        command.args(&self.args).current_dir(&self.cwd);
        if let Some(thread) = self.notes.as_ref().and_then(|n| n.context.thread.as_ref()) {
            command.env(crate::askpass::THREAD_ENV, thread);
        }
        // Keep the user's launcher (including account wrappers) and its model catalog.
        // Without a local CLI, codex-acp can still use its bundled Codex.
        if self.agent == AgentKind::Codex
            && codex_path.is_none()
            && let Some(cli) = executable_on_path("codex", path)
        {
            command.env("CODEX_PATH", cli);
        }
        command
    }

    pub fn codex(cwd: PathBuf) -> Self {
        Self { agent: AgentKind::Codex, binary: "codex-acp".into(), args: Vec::new(), ..Self::antigravity(cwd) }
    }

    /// Google's Antigravity CLI, `agy` on `PATH`.
    pub fn antigravity(cwd: PathBuf) -> Self {
        Self {
            agent: AgentKind::Antigravity,
            binary: "agy".into(),
            args: vec!["acp".into()],
            cwd,
            model: None,
            effort: None,
            permission_mode: PermissionMode::default(),
            resume: None,
            eighty_twenty: true,
            notes: None,
        }
    }

    /// What `session/new` and `session/resume` are given. Both adapters append TJ’s instructions.
    fn session_params(&self) -> Value {
        let servers = match &self.notes {
            Some(notes) => json!([{
                "name": "tj",
                "command": notes.binary.display().to_string(),
                "args": notes.context.to_args(),
                "env": [],
            }]),
            None => json!([]),
        };
        let mut params = json!({
            "cwd": self.cwd.display().to_string(),
            "mcpServers": servers,
        });
        let instructions = super::claude::instructions(self.notes.as_deref(), self.eighty_twenty);
        if self.agent == AgentKind::Codex {
            params["systemPrompt"] = json!({
                "mode": "append",
                "content": [{"type": "text", "text": format!(
                    "When you need to ask the user a question, use request_user_input_async when available so TJ can show its question dialog.\n\n{instructions}"
                )}],
            });
        } else {
            params["_meta"] = json!({"antigravity": {"systemPrompt": {"append": instructions}}});
        }
        params
    }
}

/// Whether `name` is an executable on `PATH`.
pub fn on_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| executable_on_path(name, &path).is_some())
}

/// Whether the `codex` CLI is available via `CODEX_PATH` or `PATH`.
pub fn codex_cli_available() -> bool {
    codex_cli_available_with(std::env::var_os("PATH").as_deref(), std::env::var_os("CODEX_PATH").as_deref())
}

fn codex_cli_available_with(path: Option<&std::ffi::OsStr>, codex_path: Option<&std::ffi::OsStr>) -> bool {
    match codex_path.filter(|p| !p.is_empty()) {
        Some(cli) => {
            let p = Path::new(cli);
            if p.components().count() > 1 {
                is_executable_file(p)
            } else {
                path.is_some_and(|path| cli.to_str().is_some_and(|name| executable_on_path(name, path).is_some()))
            }
        }
        None => path.is_some_and(|path| executable_on_path("codex", path).is_some()),
    }
}

pub(crate) fn executable_on_path(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    // The adapter runs in the project directory. Never resolve a relative entry there.
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|file| is_executable_file(file))
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// The Antigravity mode a permission mode runs as. There is no "nothing asks" mode, so Full access
/// runs as Auto and the thread approves whatever is still asked.
pub fn mode_id(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Ask => "default",
        PermissionMode::AcceptEdits => "accept-edits",
        PermissionMode::Auto | PermissionMode::FullAccess => "auto",
        PermissionMode::Plan => "plan",
    }
}

/// The modes a session offers, as TJ's permission modes with the agent's names and
/// descriptions. Only Antigravity needs a synthetic Full access option.
pub fn mode_choices(modes: &Value, label: &str) -> Vec<ModeChoice> {
    let mut choices: Vec<ModeChoice> = modes["availableModes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|m| {
            let mode = mode_from_id(m["id"].as_str()?)?;
            Some(ModeChoice {
                mode,
                name: m["name"].as_str().map(str::to_owned).unwrap_or_else(|| mode.label().into()),
                description: m["description"].as_str().unwrap_or_default().to_string(),
            })
        })
        .collect();
    if label == AgentKind::Antigravity.label() && choices.iter().any(|c| c.mode == PermissionMode::Auto) {
        choices.push(ModeChoice {
            mode: PermissionMode::FullAccess,
            name: PermissionMode::FullAccess.label().into(),
            description: format!("TJ approves everything {label} asks; {label} runs in Auto."),
        });
    }
    choices
}

/// Antigravity's modes as `agy` 1.5.19 describes them, for a thread whose session hasn't
/// started yet.
pub fn antigravity_modes() -> Vec<ModeChoice> {
    let modes = json!({ "availableModes": [
        { "id": "default", "name": "Default", "description": "Ask before edits and commands, per your permission settings." },
        { "id": "accept-edits", "name": "Accept edits", "description": "Approve file edits in the workspace without asking." },
        { "id": "auto", "name": "Auto", "description": "Approve edits and safe commands; ask before irreversible actions." },
        { "id": "plan", "name": "Plan", "description": "Plan carefully before executing a task." },
    ]});
    mode_choices(&modes, AgentKind::Antigravity.label())
}

fn mode_from_id(id: &str) -> Option<PermissionMode> {
    match id {
        "read-only" | "default" => Some(PermissionMode::Ask),
        "workspace-write" | "accept-edits" => Some(PermissionMode::AcceptEdits),
        "agent" | "auto" => Some(PermissionMode::Auto),
        "agent-full-access" => Some(PermissionMode::FullAccess),
        "plan" => Some(PermissionMode::Plan),
        _ => None,
    }
}

/// A running ACP agent.
pub struct AcpSession {
    inner: Arc<Inner>,
}

struct Inner {
    agent: AgentKind,
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    next_id: AtomicU64,
    /// Requests sent to the agent that wait for a response, by id.
    pending: Mutex<HashMap<u64, Pending>>,
    state: Mutex<State>,
    tx: smol::channel::Sender<AgentEvent>,
    /// Antigravity runs a separate quota command. Codex uses the existing ACP connection.
    usage: Option<(PathBuf, PathBuf)>,
    /// A quota check is running; another isn't started meanwhile.
    usage_busy: AtomicBool,
}

enum Pending {
    /// Startup blocks on the answer.
    Wait(mpsc::Sender<Result<Value, String>>),
    /// A turn, started then on this model; its response ends it.
    Prompt(Instant, Option<String>),
    /// Only a failure matters: it's shown as "Could not {what}".
    Report(&'static str),
}

#[derive(Default)]
struct State {
    quota_supported: bool,
    /// Set once the session exists; until then the UI's calls wait in `queued`.
    session_id: Option<String>,
    queued: Vec<Op>,
    /// Questions the user hasn't answered: TJ's id -> the agent's request id and options.
    asked: HashMap<String, Asked>,
    /// The mode TJ last set, so the agent's own changes can be told apart.
    mode: Option<&'static str>,
    /// Which settings the agent offers through `session/set_config_option`.
    config: HashSet<String>,
    /// The model and thinking level the session started with: "default" goes back to them.
    default_model: Option<String>,
    /// The model the next prompt runs on.
    model: Option<String>,
    default_effort: Option<String>,
}

struct Asked {
    rpc_id: Value,
    kind: AskedKind,
}

enum AskedKind {
    /// A `session/request_permission` prompt, with the options the agent offered.
    Permission(Vec<Value>),
    /// An `elicitation/create` carrying `ask_question`'s questions.
    Questions(Vec<ElicitedQuestion>),
    /// Any other `elicitation/create` (a form or link from an MCP server or the agent).
    Elicitation,
}

#[derive(Clone, Debug, PartialEq)]
struct ElicitedQuestion {
    /// Schema key for selected option(s), e.g. `"q1"`.
    select_key: String,
    codex_other: bool,
    /// Schema key for a free-form "Other" answer, e.g. `"q1_other"`.
    other_key: Option<String>,
    question: String,
    /// `(const_value, title)` pairs, in schema order.
    options: Vec<(String, String)>,
    multi: bool,
}

/// Something for the session, sent when it exists.
enum Op {
    Prompt(Vec<Value>),
    Cancel,
    Mode(PermissionMode),
    Model(Option<String>),
    Effort(Option<String>),
}

impl AcpSession {
    /// Start the agent and return the session plus the channel its events arrive on. The
    /// session itself is set up in the background; calls made before it's ready wait.
    pub fn spawn(options: &AcpOptions) -> anyhow::Result<(Self, smol::channel::Receiver<AgentEvent>)> {
        let (session, rx) = Self::connect(options)?;
        let label = options.agent.label();
        {
            let (inner, options) = (session.inner.clone(), options.clone());
            std::thread::spawn(move || {
                if let Err(err) = inner.start(&options) {
                    inner.emit(AgentEvent::Error(format!("{label} could not start a session: {err}")));
                    // Nothing works without a session; the thread sees the process end.
                    let _ = inner.child.lock().unwrap().kill();
                }
            });
        }
        Ok((session, rx))
    }

    /// Start just the transport so account checks never open a conversation.
    fn connect(options: &AcpOptions) -> anyhow::Result<(Self, smol::channel::Receiver<AgentEvent>)> {
        let mut command =
            options.command(&std::env::var_os("PATH").unwrap_or_default(), std::env::var_os("CODEX_PATH").as_deref());
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().with_context(|| format!("could not start {}", options.binary.display()))?;
        let stdin = child.stdin.take().context("agent stdin")?;
        let stdout = child.stdout.take().context("agent stdout")?;
        let stderr = child.stderr.take().context("agent stderr")?;

        let (tx, rx) = smol::channel::unbounded();
        let inner = Arc::new(Inner {
            agent: options.agent,
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            next_id: AtomicU64::new(1),
            pending: Mutex::default(),
            state: Mutex::new(State { ..Default::default() }),
            tx,
            usage: (options.agent == AgentKind::Antigravity).then(|| (options.binary.clone(), options.cwd.clone())),
            usage_busy: AtomicBool::new(false),
        });

        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        {
            let tail = stderr_tail.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let mut tail = tail.lock().unwrap();
                    if tail.len() == STDERR_LINES_KEPT {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            });
        }
        {
            let inner = inner.clone();
            std::thread::spawn(move || {
                let mut parser = Parser::default();
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    inner.receive(&line, &mut parser);
                }
                // stdout closed: the process is ending. Startup stops waiting.
                inner.pending.lock().unwrap().clear();
                let code = inner.child.lock().unwrap().wait().ok().and_then(|status| status.code());
                let stderr = stderr_tail.lock().unwrap().iter().cloned().collect::<Vec<_>>().join("\n");
                inner.emit(AgentEvent::Exited { code, stderr });
            });
        }
        Ok((Self { inner }, rx))
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        let _ = self.inner.child.lock().unwrap().kill();
    }
}

impl Inner {
    fn emit(&self, event: AgentEvent) {
        let _ = self.tx.send_blocking(event);
    }

    fn write(&self, message: &Value) -> anyhow::Result<()> {
        let mut stdin = self.stdin.lock().unwrap();
        serde_json::to_writer(&mut *stdin, message)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    fn request(&self, method: &str, params: Value, pending: Pending) -> anyhow::Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending.lock().unwrap().insert(id, pending);
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
    }

    fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        self.write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    fn reply(&self, id: &Value, result: Value) -> anyhow::Result<()> {
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    /// Send a request and wait for its result. Only startup does this.
    fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        self.request(method, params, Pending::Wait(tx)).map_err(|err| format!("{err:#}"))?;
        match rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!("no answer to {method}")),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("the process ended".into()),
        }
    }

    fn initialize(&self) -> Result<Value, String> {
        self.call(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                    "elicitation": { "form": {}, "url": {} },
                },
                "clientInfo": { "name": "tj", "title": "TJ", "version": env!("CARGO_PKG_VERSION") },
            }),
        )
    }

    /// Say hello, open (or continue) the session, apply the thread's settings, then send what
    /// the UI asked for in the meantime.
    fn start(self: &Arc<Self>, options: &AcpOptions) -> Result<(), String> {
        let hello = self.initialize()?;
        if self.agent == AgentKind::Codex && hello["agentCapabilities"]["quota"].is_object() {
            self.state.lock().unwrap().quota_supported = true;
            self.refresh_usage();
        }
        let version = hello["agentInfo"]["version"].as_str().map(str::to_owned);
        let can_resume = hello["agentCapabilities"]["sessionCapabilities"].get("resume").is_some();
        let label = self.agent.label();

        let params = options.session_params();
        let mut session = None;
        if let Some(id) = options.resume.clone() {
            let mut resume = params.clone();
            resume["sessionId"] = json!(id);
            match can_resume.then(|| self.call("session/resume", resume)) {
                Some(Ok(reply)) => session = Some((id, reply)),
                Some(Err(err)) => self.emit(AgentEvent::Error(format!(
                    "Could not continue the earlier {label} conversation ({err}). This is a new one."
                ))),
                None => self.emit(AgentEvent::Error(format!(
                    "{label} can't continue an earlier conversation. This is a new one."
                ))),
            }
        }
        let (session_id, reply) = match session {
            Some(session) => session,
            None => {
                let reply = self.call("session/new", params).map_err(|err| signed_out_hint(label, err))?;
                let id = reply["sessionId"].as_str().ok_or("it gave no session id")?.to_string();
                (id, reply)
            }
        };

        // Antigravity names the account's plan ("Google AI Pro").
        if let Some(tier) = reply["_meta"]["antigravity"]["tier"]["name"].as_str().filter(|t| !t.is_empty()) {
            self.emit(AgentEvent::Plan(tier.to_string()));
        }
        let catalog = Catalog::read(&reply);
        self.emit(AgentEvent::SessionInfo { session_id: session_id.clone(), model: catalog.current_name() });
        if !catalog.models.is_empty() {
            self.emit(AgentEvent::Models(catalog.choices(label)));
        }
        let requested_mode = self.wire_mode(options.permission_mode);
        let needs_mode = reply["modes"]["currentModeId"].as_str().unwrap_or("default") != requested_mode;
        if needs_mode && self.agent == AgentKind::Codex {
            self.call("session/set_mode", json!({"sessionId": session_id, "modeId": requested_mode}))?;
        }
        // Wait for Codex to apply the model before its effort, and both before the
        // first prompt. A rejected setting must not silently run on another model.
        if self.agent == AgentKind::Codex {
            for (key, value) in [("model", &options.model), (CODEX_EFFORT, &options.effort)] {
                if let Some(value) = value
                    && catalog.config.contains(key)
                {
                    self.call(
                        "session/set_config_option",
                        json!({"sessionId":session_id,"configId":key,"value":value}),
                    )?;
                }
            }
        }
        let modes = mode_choices(&reply["modes"], label);
        if !modes.is_empty() {
            self.emit(AgentEvent::Modes(modes));
        }
        self.emit(AgentEvent::Started {
            version,
            permission_mode: Some(options.permission_mode),
            commands: Vec::new(),
        });

        let mut state = self.state.lock().unwrap();
        state.config = catalog.config.clone();
        state.default_model = catalog.current_model.clone();
        state.model = catalog.current_model.clone();
        state.default_effort = catalog.current_effort;
        let mut ops = Vec::new();
        if needs_mode && self.agent != AgentKind::Codex {
            ops.push(Op::Mode(options.permission_mode));
        } else {
            state.mode = Some(self.wire_mode(options.permission_mode));
        }
        if options.model.is_some() && !(self.agent == AgentKind::Codex && state.config.contains("model")) {
            ops.push(Op::Model(options.model.clone()));
        }
        if options.effort.is_some() && !(self.agent == AgentKind::Codex && state.config.contains(CODEX_EFFORT)) {
            ops.push(Op::Effort(options.effort.clone()));
        }
        ops.append(&mut state.queued);
        state.session_id = Some(session_id.clone());
        for op in ops {
            if let Err(err) = self.send(&mut state, &session_id, op) {
                self.emit(AgentEvent::Error(format!("{err:#}")));
            }
        }
        Ok(())
    }

    /// Send `op` now if the session exists, else once it does.
    fn op(&self, op: Op) -> anyhow::Result<()> {
        let mut state = self.state.lock().unwrap();
        match state.session_id.clone() {
            Some(id) => self.send(&mut state, &id, op),
            None => {
                state.queued.push(op);
                Ok(())
            }
        }
    }

    fn send(&self, state: &mut State, session: &str, op: Op) -> anyhow::Result<()> {
        match op {
            Op::Prompt(blocks) => self.request(
                "session/prompt",
                json!({ "sessionId": session, "prompt": blocks }),
                Pending::Prompt(Instant::now(), state.model.clone()),
            ),
            Op::Cancel => {
                // Open permissions and elicitations are answered as cancelled, as the protocol asks.
                for (id, asked) in state.asked.drain() {
                    let reply = match asked.kind {
                        AskedKind::Permission(_) => json!({ "outcome": { "outcome": "cancelled" } }),
                        AskedKind::Questions(_) | AskedKind::Elicitation => json!({ "action": "cancel" }),
                    };
                    self.reply(&asked.rpc_id, reply)?;
                    self.emit(AgentEvent::PermissionWithdrawn { id });
                }
                self.notify("session/cancel", json!({ "sessionId": session }))
            }
            Op::Mode(mode) => {
                state.mode = Some(self.wire_mode(mode));
                self.request(
                    "session/set_mode",
                    json!({ "sessionId": session, "modeId": self.wire_mode(mode) }),
                    Pending::Report("change mode"),
                )
            }
            Op::Model(model) => {
                let Some(model) = model.or(state.default_model.clone()) else { return Ok(()) };
                state.model = Some(model.clone());
                if state.config.contains("model") {
                    self.set_config(session, "model", &model, "switch model")
                } else {
                    self.request(
                        "session/set_model",
                        json!({ "sessionId": session, "modelId": model }),
                        Pending::Report("switch model"),
                    )
                }
            }
            Op::Effort(effort) => match effort.or(state.default_effort.clone()) {
                Some(effort) if state.config.contains(CODEX_EFFORT) => {
                    self.set_config(session, CODEX_EFFORT, &effort, "change reasoning effort")
                }
                Some(effort) if state.config.contains(EFFORT_OPTION) => {
                    self.set_config(session, EFFORT_OPTION, &effort, "change thinking level")
                }
                _ => Ok(()),
            },
        }
    }

    fn set_config(&self, session: &str, id: &str, value: &str, what: &'static str) -> anyhow::Result<()> {
        self.request(
            "session/set_config_option",
            json!({ "sessionId": session, "configId": id, "value": value }),
            Pending::Report(what),
        )
    }

    fn receive(self: &Arc<Self>, line: &str, parser: &mut Parser) {
        let Ok(message) = serde_json::from_str::<Value>(line) else { return };
        match (message.get("method").and_then(Value::as_str), message.get("id")) {
            (Some("session/request_permission"), Some(id)) => self.ask(id.clone(), &message["params"], parser),
            (Some("elicitation/create"), Some(id)) => self.elicit(id.clone(), &message["params"]),
            (Some(method), Some(id)) => {
                // Only what TJ said it offers is asked for; anything else is refused.
                let error = json!({ "code": -32601, "message": format!("TJ does not offer {method}") });
                let _ = self.write(&json!({ "jsonrpc": "2.0", "id": id, "error": error }));
            }
            (Some("session/update"), None) => {
                let update = &message["params"]["update"];
                // Codex can start a turn after an asynchronous answer, with no
                // session/prompt RPC to finish it. Only trust the parent session.
                if self.agent == AgentKind::Codex
                    && update["sessionUpdate"] == "session_info_update"
                    && let Some(status) = update["_meta"]["codex"]["threadStatus"]["type"].as_str()
                    && let Some(session) = message["params"]["sessionId"].as_str()
                    && self.state.lock().unwrap().session_id.as_deref() == Some(session)
                {
                    let prompted = self.pending.lock().unwrap().values().any(|p| matches!(p, Pending::Prompt(..)));
                    if let Some(event) = parser.codex_status(status, prompted) {
                        self.emit(event);
                    }
                }
                if update["sessionUpdate"] == "current_mode_update" {
                    self.mode_changed(update["currentModeId"].as_str().unwrap_or_default());
                }
                for event in parser.update(update) {
                    self.emit(event);
                }
            }
            (Some("quota/status_update"), None) if self.agent == AgentKind::Codex => {
                if let Ok(windows) = codex_windows(&message["params"]) {
                    self.emit(AgentEvent::Usage { windows, complete: true });
                }
            }
            (Some(_), None) => {}
            (None, Some(id)) => self.finish(id, &message, parser),
            (None, None) => {}
        }
    }

    /// Read the account's quota in the background; it arrives as [`AgentEvent::Usage`].
    fn refresh_usage(self: &Arc<Self>) {
        if self.usage.is_none() && !self.state.lock().unwrap().quota_supported {
            return;
        }
        if self.usage_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.clone();
        std::thread::spawn(move || {
            let result = match &inner.usage {
                Some((binary, cwd)) => antigravity_usage(binary, cwd),
                None => inner.read_codex_usage(),
            };
            match result {
                Ok(windows) if inner.agent == AgentKind::Codex || !windows.is_empty() => {
                    inner.emit(AgentEvent::Usage { windows, complete: true })
                }
                Ok(_) => {}
                // Not worth a notice: the panel keeps what it had.
                Err(err) => eprintln!("tj: could not read {}'s usage: {err:#}", inner.agent.label()),
            }
            inner.usage_busy.store(false, Ordering::SeqCst);
        });
    }

    fn read_codex_usage(&self) -> anyhow::Result<Vec<UsageWindow>> {
        let reply = self.call("quota/status", json!({})).map_err(anyhow::Error::msg)?;
        codex_windows(&reply)
    }

    fn wire_mode(&self, mode: PermissionMode) -> &'static str {
        if self.agent == AgentKind::Codex {
            match mode {
                PermissionMode::Ask | PermissionMode::Plan => "read-only",
                PermissionMode::AcceptEdits => "workspace-write",
                PermissionMode::Auto => "agent",
                PermissionMode::FullAccess => "agent-full-access",
            }
        } else {
            mode_id(mode)
        }
    }

    /// The agent changed mode. It says so after TJ's own changes too; those are skipped.
    fn mode_changed(&self, id: &str) {
        let mut state = self.state.lock().unwrap();
        let Some(mode) = mode_from_id(id) else { return };
        if state.mode == Some(self.wire_mode(mode)) {
            return;
        }
        state.mode = Some(self.wire_mode(mode));
        self.emit(AgentEvent::Started { version: None, permission_mode: Some(mode), commands: Vec::new() });
    }

    /// A response to one of TJ's requests.
    fn finish(self: &Arc<Self>, id: &Value, message: &Value, parser: &mut Parser) {
        let Some(pending) = id.as_u64().and_then(|id| self.pending.lock().unwrap().remove(&id)) else { return };
        let result = match message.get("error") {
            Some(error) => Err(error_text(error)),
            None => Ok(message["result"].clone()),
        };
        match pending {
            Pending::Wait(tx) => {
                let _ = tx.send(result);
            }
            Pending::Prompt(started, model) => {
                let cost = result.as_ref().ok().and_then(|reply| match self.agent {
                    AgentKind::Codex => super::pricing::codex_cost(reply),
                    AgentKind::Antigravity => super::pricing::antigravity_cost(model.as_deref()?, &reply["usage"]),
                    _ => None,
                });
                if let Some(cost) = cost {
                    self.emit(AgentEvent::CostEstimate(cost));
                }
                parser.end_turn();
                self.emit(turn_finished(self.agent.label(), result, started.elapsed()));
                // ThreadView requests usage on TurnFinished. Standalone agy sessions
                // also refresh here, with concurrent requests coalesced.
                if self.usage.is_some() {
                    self.refresh_usage();
                }
            }
            Pending::Report(what) => {
                if let Err(err) = result {
                    self.emit(AgentEvent::Error(format!("Could not {what}: {err}")));
                }
            }
        }
    }

    /// The agent asks before a tool call.
    fn ask(&self, rpc_id: Value, params: &Value, parser: &mut Parser) {
        let options: Vec<Value> = params["options"].as_array().cloned().unwrap_or_default();
        let call = &params["toolCall"];
        // The call's card shows first, so the question has something to point at.
        for event in parser.update(call) {
            self.emit(event);
        }
        let (tool_name, input) = map_tool(call);
        let id = format!("acp-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let request = PermissionRequest {
            id: id.clone(),
            tool_name,
            tool_use_id: call["toolCallId"].as_str().map(str::to_owned),
            description: tool_args(call).get("toolSummary").and_then(Value::as_str).map(str::to_owned),
            input,
            suggestions: Vec::new(),
            reason: None,
            no_standing_grant: pick(&options, &["allow_always"]).is_none(),
        };
        self.state.lock().unwrap().asked.insert(id, Asked { rpc_id, kind: AskedKind::Permission(options) });
        self.emit(AgentEvent::PermissionRequested(request));
    }

    /// The agent (or an MCP server behind it) asks the user for input (`elicitation/create`).
    fn elicit(&self, rpc_id: Value, params: &Value) {
        let id = format!("acp-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let tool_use_id = params["toolCallId"].as_str().map(str::to_owned);
        let (tool_name, input, kind) = match parse_question_elicitation(params) {
            Some((questions, input)) => ("AskUserQuestion".into(), input, AskedKind::Questions(questions)),
            None => {
                (ELICITATION_TOOL.into(), map_elicitation_input(params, self.agent.label()), AskedKind::Elicitation)
            }
        };
        let request = PermissionRequest {
            id: id.clone(),
            tool_name,
            tool_use_id,
            description: None,
            input,
            suggestions: Vec::new(),
            reason: None,
            no_standing_grant: true,
        };
        self.state.lock().unwrap().asked.insert(id, Asked { rpc_id, kind });
        self.emit(AgentEvent::PermissionRequested(request));
    }
}

impl AgentSession for AcpSession {
    fn send_message(&self, text: &str, images: &[PromptImage]) -> anyhow::Result<()> {
        self.inner.op(Op::Prompt(prompt_blocks(text, images)))
    }

    fn respond(&self, request: &PermissionRequest, decision: Decision) -> anyhow::Result<()> {
        let inner = &self.inner;
        let Some(asked) = inner.state.lock().unwrap().asked.remove(&request.id) else { return Ok(()) };
        let reply = match asked.kind {
            AskedKind::Permission(options) => {
                let wanted: &[&str] = match decision {
                    Decision::Approve | Decision::Answer { .. } | Decision::StartPlan { .. } => {
                        &["allow_once", "allow_always"]
                    }
                    Decision::ApproveForSession => &["allow_always", "allow_once"],
                    Decision::Decline { .. } | Decision::Cancel | Decision::Elicit { .. } => {
                        &["reject_once", "reject_always"]
                    }
                };
                let outcome = match pick(&options, wanted) {
                    Some(option) => json!({ "outcome": "selected", "optionId": option }),
                    None => json!({ "outcome": "cancelled" }),
                };
                json!({ "outcome": outcome })
            }
            AskedKind::Questions(questions) => question_elicitation_reply(&questions, &decision),
            AskedKind::Elicitation => general_elicitation_reply(&decision),
        };
        inner.reply(&asked.rpc_id, reply)?;
        if decision == Decision::Cancel {
            inner.op(Op::Cancel)?;
        }
        Ok(())
    }

    fn interrupt(&self) -> anyhow::Result<()> {
        self.inner.op(Op::Cancel)
    }

    fn set_permission_mode(&self, mode: PermissionMode) -> anyhow::Result<()> {
        self.inner.op(Op::Mode(mode))
    }

    fn set_model(&self, model: Option<&str>) -> anyhow::Result<()> {
        self.inner.op(Op::Model(model.map(str::to_owned)))
    }

    fn set_effort(&self, effort: Option<&str>) -> anyhow::Result<()> {
        self.inner.op(Op::Effort(effort.map(str::to_owned)))
    }

    fn request_usage(&self) -> anyhow::Result<()> {
        self.inner.refresh_usage();
        Ok(())
    }
}

/// Discover the model menu without creating a session or spending a turn.
pub fn codex_models(cwd: &Path) -> anyhow::Result<Vec<ModelChoice>> {
    let (session, _events) = AcpSession::connect(&AcpOptions::codex(cwd.to_owned()))?;
    session.inner.initialize().map_err(anyhow::Error::msg)?;
    let reply = session.inner.call("session/options", json!({"cwd":cwd})).map_err(anyhow::Error::msg)?;
    let catalog = Catalog::read(&reply);
    anyhow::ensure!(!catalog.models.is_empty(), "codex-acp returned no models");
    Ok(catalog.choices("Codex"))
}

/// Query the signed-in account even when the active thread hasn't sent a prompt.
pub fn codex_usage(cwd: &Path) -> anyhow::Result<Vec<UsageWindow>> {
    let (session, _events) = AcpSession::connect(&AcpOptions::codex(cwd.to_owned()))?;
    let hello = session.inner.initialize().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(hello["agentCapabilities"]["quota"].is_object(), "codex-acp does not offer quota/status");
    session.inner.read_codex_usage()
}

/// Both quota/status and quota/status_update carry a snapshot of all pools.
/// A weekly-only plan can report its week as the primary meter.
fn codex_windows(snapshot: &Value) -> anyhow::Result<Vec<UsageWindow>> {
    let mut windows = Vec::new();
    for pool in snapshot["pools"].as_array().context("missing Codex quota pools")? {
        let Some(pool_id) = pool["poolId"].as_str() else { continue };
        let scope = (pool_id != "codex").then(|| pool["label"].as_str().unwrap_or(pool_id).to_owned());
        for meter in pool["meters"].as_array().into_iter().flatten() {
            // A credit balance has no percentage or time window.
            let Some(percent) = meter["usedPercent"].as_f64() else { continue };
            let period = match meter["window"].as_str() {
                Some("PT5H") => "five_hour",
                Some("P7D") => "seven_day",
                Some("P1D") => "daily",
                Some("P1M") => "monthly",
                Some(other) => other,
                None => meter["meterId"].as_str().unwrap_or("quota"),
            };
            windows.push(UsageWindow {
                id: if scope.is_some() { format!("{period}:{pool_id}") } else { period.to_owned() },
                scope: scope.clone(),
                utilization: (percent / 100.0).clamp(0.0, 1.0),
                resets_at: meter["resetsAt"]
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.timestamp()),
                always_shown: true,
                ..Default::default()
            });
        }
    }
    Ok(windows)
}

/// Antigravity's usage limits, as its `/usage` screen shows them. `agy` prints them for a
/// slash command in print mode without asking a model or saving a conversation, so this
/// costs nothing. Blocking (about a second and a half).
pub fn antigravity_usage(binary: &Path, cwd: &Path) -> anyhow::Result<Vec<UsageWindow>> {
    let output = Command::new(binary)
        .args(["-p", "/usage", "--output-format", "json"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("could not start {}", binary.display()))?;
    anyhow::ensure!(
        output.status.success(),
        "{} -p /usage exited with {}: {}",
        binary.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let reply: Value = serde_json::from_slice(&output.stdout).context("reading agy's /usage reply")?;
    Ok(quota_windows(&reply["command"]["data"]))
}

/// Each model group's 5-hour and weekly limits, as windows scoped to the group ("Gemini").
pub fn quota_windows(data: &Value) -> Vec<UsageWindow> {
    let groups = data["groups"].as_array().map(Vec::as_slice).unwrap_or_default();
    groups
        .iter()
        .flat_map(|group| {
            let name = group["name"].as_str().unwrap_or_default();
            let scope =
                name.strip_suffix(" models").or_else(|| name.strip_suffix(" Models")).unwrap_or(name).to_string();
            let buckets = group["buckets"].as_array().map(Vec::as_slice).unwrap_or_default();
            buckets.iter().filter_map(move |bucket| {
                let remaining = bucket["remaining_fraction"].as_f64()?;
                let kind = match bucket["window"].as_str() {
                    Some("5h") => "five_hour",
                    Some("weekly") => "seven_day",
                    _ => bucket["id"].as_str()?,
                };
                // An untouched limit has no reset time (it says 1970).
                let resets_at = bucket["reset_time"]
                    .as_str()
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.timestamp())
                    .filter(|&t| t > 0);
                Some(UsageWindow {
                    id: format!("{kind}:{scope}"),
                    utilization: (1.0 - remaining).clamp(0.0, 1.0),
                    resets_at,
                    severity: None,
                    scope: Some(scope.clone()),
                    spend: None,
                    always_shown: true,
                })
            })
        })
        .collect()
}

/// A prompt's content blocks: images first, then the text.
pub fn prompt_blocks(text: &str, images: &[PromptImage]) -> Vec<Value> {
    use base64::Engine as _;
    let mut blocks: Vec<Value> = images
        .iter()
        .map(|image| {
            json!({
                "type": "image",
                "mimeType": image.media_type,
                "data": base64::engine::general_purpose::STANDARD.encode(image.data.as_slice()),
            })
        })
        .collect();
    if !text.is_empty() || blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    blocks
}

/// The first of `kinds` the agent offers, as its option id.
fn pick(options: &[Value], kinds: &[&str]) -> Option<String> {
    kinds.iter().find_map(|kind| {
        options.iter().find(|o| o["kind"] == *kind).and_then(|o| o["optionId"].as_str()).map(str::to_owned)
    })
}

fn error_text(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("unknown error");
    match error["data"].as_str().or_else(|| error["data"]["message"].as_str()) {
        Some(detail) if !detail.is_empty() && detail != message => format!("{message}: {detail}"),
        _ => message.to_string(),
    }
}

/// Starting a session fails this way when the agent isn't signed in.
fn signed_out_hint(label: &str, err: String) -> String {
    let lower = err.to_lowercase();
    if lower.contains("auth") || lower.contains("sign in") || lower.contains("log in") || lower.contains("login") {
        format!("{err}. Sign in from the agent menu under the prompt (Sign in to {label}…), then send again.")
    } else {
        err
    }
}

/// The event a turn's response ends it with.
fn turn_finished(label: &str, result: Result<Value, String>, took: Duration) -> AgentEvent {
    let duration_ms = Some(took.as_millis() as u64);
    let (is_error, error) = match result {
        Ok(reply) => match reply["stopReason"].as_str().unwrap_or("end_turn") {
            "max_tokens" => (true, Some("The reply reached the model's length limit.".to_string())),
            "max_turn_requests" => (true, Some(format!("The turn reached {label}'s limit on model requests."))),
            "refusal" => (true, Some("The model refused to go on.".to_string())),
            _ => (false, None),
        },
        Err(err) => (true, Some(err)),
    };
    AgentEvent::TurnFinished { cost_usd: None, process_total_usd: None, duration_ms, is_error, error }
}

/// The thinking-level setting's id.
const EFFORT_OPTION: &str = "thought_level";
const CODEX_EFFORT: &str = "reasoning_effort";

/// The models a new session describes.
#[derive(Debug, Default)]
struct Catalog {
    /// (value, name, thinking levels) per model.
    models: Vec<(String, String, Vec<String>)>,
    current_model: Option<String>,
    current_effort: Option<String>,
    config: HashSet<String>,
}

impl Catalog {
    /// Read `configOptions` (model and thinking level as separate settings), else the older
    /// `models` list (one id per model and level).
    fn read(reply: &Value) -> Self {
        let options = reply["configOptions"].as_array().cloned().unwrap_or_default();
        let config = options.iter().filter_map(|o| o["id"].as_str()).map(str::to_owned).collect();
        let option = |id: &str| options.iter().find(|o| o["id"] == id);
        let ids: Vec<&str> = reply["models"]["availableModels"]
            .as_array()
            .map(|models| models.iter().filter_map(|m| m["modelId"].as_str()).collect())
            .unwrap_or_default();
        if let Some(model) = option("model") {
            let effort = option(CODEX_EFFORT).or_else(|| option(EFFORT_OPTION));
            let levels: Vec<String> = effort
                .and_then(|o| o["options"].as_array())
                .map(|levels| levels.iter().filter_map(|l| l["value"].as_str()).map(str::to_owned).collect())
                .unwrap_or_default();
            let models = model["options"]
                .as_array()
                .map(|choices| {
                    choices
                        .iter()
                        .filter_map(|choice| {
                            let value = choice["value"].as_str()?;
                            let name = choice["name"].as_str().unwrap_or(value);
                            // Codex lists model[effort] pairs on live sessions. Its session/options
                            // reply only describes the selected model's levels.
                            let efforts = if option(CODEX_EFFORT).is_some() {
                                let pairs: Vec<_> = ids
                                    .iter()
                                    .filter_map(|id| {
                                        id.strip_prefix(value)?.strip_prefix('[')?.strip_suffix(']').map(str::to_owned)
                                    })
                                    .collect();
                                if pairs.is_empty() && model["currentValue"] == value { levels.clone() } else { pairs }
                            } else {
                                levels
                                    .iter()
                                    .filter(|level| ids.contains(&format!("{value}-{level}").as_str()))
                                    .cloned()
                                    .collect()
                            };
                            Some((value.to_string(), name.to_string(), efforts))
                        })
                        .collect()
                })
                .unwrap_or_default();
            return Self {
                models,
                current_model: model["currentValue"].as_str().map(str::to_owned),
                current_effort: effort.and_then(|o| o["currentValue"].as_str()).map(str::to_owned),
                config,
            };
        }
        let models = reply["models"]["availableModels"]
            .as_array()
            .map(|models| {
                models
                    .iter()
                    .filter_map(|m| {
                        let id = m["modelId"].as_str()?;
                        Some((id.to_string(), m["name"].as_str().unwrap_or(id).to_string(), Vec::new()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            models,
            current_model: reply["models"]["currentModelId"].as_str().map(str::to_owned),
            current_effort: None,
            config,
        }
    }

    fn current_name(&self) -> Option<String> {
        let current = self.current_model.as_deref()?;
        self.models.iter().find(|(value, ..)| value == current).map(|(_, name, _)| name.clone())
    }

    /// The model menu: "Default" (what the agent starts with), then each model.
    fn choices(&self, label: &str) -> Vec<ModelChoice> {
        let default = ModelChoice {
            value: "default".into(),
            name: "Default".into(),
            description: match self.current_name() {
                Some(name) => format!("{label}'s default, {name}"),
                None => format!("{label}'s default model"),
            },
            resolved: self.current_name(),
            efforts: self
                .current_model
                .as_ref()
                .and_then(|current| self.models.iter().find(|(value, ..)| value == current))
                .map(|(.., efforts)| efforts.clone())
                .unwrap_or_default(),
        };
        std::iter::once(default)
            .chain(self.models.iter().map(|(value, name, efforts)| ModelChoice {
                value: value.clone(),
                name: name.clone(),
                description: String::new(),
                resolved: Some(name.clone()),
                efforts: efforts.clone(),
            }))
            .collect()
    }
}

/// Turns `session/update`s into [`AgentEvent`]s. One parser reads one process.
#[derive(Default)]
pub struct Parser {
    /// Start of a Codex turn with no matching prompt request.
    independent_turn: Option<Instant>,
    /// Assistant text is streaming; the next chunk continues its block.
    in_text: bool,
    started: HashSet<String>,
    finished: HashSet<String>,
    terminal_output: HashMap<String, String>,
    extra_edits: HashMap<String, Vec<String>>,
    /// The current model's value, from the `model` setting.
    model: Option<String>,
}

impl Parser {
    pub fn update(&mut self, update: &Value) -> Vec<AgentEvent> {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                let Some(text) = update["content"]["text"].as_str().filter(|t| !t.is_empty()) else {
                    return Vec::new();
                };
                let mut events = Vec::new();
                if !self.in_text {
                    self.in_text = true;
                    events.push(AgentEvent::TextStarted);
                }
                events.push(AgentEvent::TextDelta(text.to_string()));
                events
            }
            "tool_call" | "tool_call_update" => self.tool(update),
            "usage_update" => {
                vec![AgentEvent::Context { tokens: update["used"].as_u64(), window: update["size"].as_u64() }]
            }
            "session_info_update" => update["title"]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| AgentEvent::Title(t.to_string()))
                .into_iter()
                .collect(),
            "available_commands_update" => {
                let commands = parse_commands(&update["availableCommands"]);
                if commands.is_empty() {
                    return Vec::new();
                }
                vec![AgentEvent::Started { version: None, permission_mode: None, commands }]
            }
            "config_option_update" => {
                let options = update["configOptions"].as_array().cloned().unwrap_or_default();
                let Some(model) = options.iter().find(|o| o["id"] == "model") else { return Vec::new() };
                let current = model["currentValue"].as_str().map(str::to_owned);
                if current.is_none() || current == self.model {
                    return Vec::new();
                }
                self.model = current.clone();
                let name = model["options"]
                    .as_array()
                    .and_then(|choices| choices.iter().find(|c| c["value"].as_str() == current.as_deref()))
                    .and_then(|c| c["name"].as_str())
                    .map(str::to_owned);
                name.or(current).map(AgentEvent::ModelInUse).into_iter().collect()
            }
            _ => Vec::new(),
        }
    }

    // Ordinary prompts end with their RPC result, which also carries errors.
    // Repeated active notifications can just mean the approval flags changed.
    fn codex_status(&mut self, status: &str, prompted: bool) -> Option<AgentEvent> {
        match status {
            "active" if !prompted && self.independent_turn.is_none() => {
                self.independent_turn = Some(Instant::now());
                Some(AgentEvent::TurnStarted)
            }
            "idle" | "systemError" => {
                let started = self.independent_turn.take()?;
                self.end_turn();
                let result =
                    if status == "idle" { Ok(Value::Null) } else { Err("Codex reported a system error.".into()) };
                Some(turn_finished("Codex", result, started.elapsed()))
            }
            _ => None,
        }
    }

    pub fn end_turn(&mut self) {
        self.in_text = false;
    }

    fn tool(&mut self, update: &Value) -> Vec<AgentEvent> {
        let Some(id) = update["toolCallId"].as_str() else { return Vec::new() };
        // Codex can report several file diffs in a single tool call. Give each
        // file its own card and close them together on the final status update.
        let mut events = Vec::new();
        if self.started.insert(id.to_string()) {
            self.in_text = false;
            let (name, input) = map_tool(update);
            events.push(AgentEvent::ToolStarted { id: id.to_string(), name, input });
            if update["kind"] == "edit" {
                for (index, diff) in update["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|item| item["type"] == "diff")
                    .enumerate()
                    .skip(1)
                {
                    let extra = format!("{id}:diff:{index}");
                    let (name, input) = map_tool(&json!({"kind":"edit","content":[diff]}));
                    self.extra_edits.entry(id.to_owned()).or_default().push(extra.clone());
                    events.push(AgentEvent::ToolStarted { id: extra, name, input });
                }
            }
        } else if id.starts_with("guardian_assessment:")
            && !self.finished.contains(id)
            && update["rawOutput"]["action"].is_object()
            && update["rawOutput"]["review"].is_object()
        {
            let result = &update["rawOutput"];
            events.push(AgentEvent::ToolUpdated {
                id: id.into(),
                name: "Guardian Review".into(),
                input: json!({"action":result["action"],"review":result["review"]}),
            });
        } else if update["rawInput"]["type"] == "webSearch" && !self.finished.contains(id) {
            let (name, input) = map_tool(update);
            events.push(AgentEvent::ToolUpdated { id: id.into(), name, input });
        }
        if let Some(data) = update["_meta"]["terminal_output_delta"]["data"].as_str() {
            let output = self.terminal_output.entry(id.to_owned()).or_default();
            // Bound memory for noisy commands and preserve UTF-8 at the cutoff.
            let room = (256 * 1024usize).saturating_sub(output.len());
            if data.len() <= room {
                output.push_str(data);
            } else if room > 0 {
                output.push_str(&data[..data.floor_char_boundary(room)]);
                output.push_str("\n… [truncated]");
            }
        }
        let status = update["status"].as_str().unwrap_or_default();
        if matches!(status, "completed" | "failed") && self.finished.insert(id.to_string()) {
            for extra in self.extra_edits.remove(id).into_iter().flatten() {
                events.push(AgentEvent::ToolFinished {
                    id: extra,
                    output: String::new(),
                    is_error: status == "failed",
                    images: Vec::new(),
                    took_ms: None,
                });
            }
            events.push(AgentEvent::ToolFinished {
                id: id.to_string(),
                output: self.terminal_output.remove(id).unwrap_or_else(|| tool_output(update)),
                is_error: status == "failed",
                images: Vec::new(),
                took_ms: None,
            });
        }
        events
    }
}

pub fn parse_commands(commands: &Value) -> Vec<SlashCommand> {
    commands
        .as_array()
        .map(|commands| {
            commands
                .iter()
                .filter_map(|c| {
                    Some(SlashCommand {
                        name: c["name"].as_str()?.trim_start_matches('/').to_string(),
                        description: c["description"].as_str().unwrap_or_default().to_string(),
                        argument_hint: c["input"]["hint"].as_str().unwrap_or_default().to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A call's arguments: Antigravity's `args`, else ACP's `rawInput`.
fn tool_args(call: &Value) -> &Value {
    if call["args"].is_object() { &call["args"] } else { &call["rawInput"] }
}

/// A tool call as the Claude Code tool it does the work of, so the thread shows it the same
/// way; the agent's own name and arguments when there is none.
pub fn map_tool(call: &Value) -> (String, Value) {
    let args = tool_args(call);
    let text = |keys: &[&str]| keys.iter().find_map(|k| args.get(*k).and_then(Value::as_str)).map(str::to_owned);
    let number = |key: &str| args.get(key).and_then(Value::as_u64);
    let title = call["title"].as_str().unwrap_or_default().to_string();
    let path = text(&["Path", "AbsolutePath", "TargetFile", "File", "path", "file_path"])
        .or_else(|| call["locations"][0]["path"].as_str().map(str::to_owned));
    // The edit's own texts, else the diff the agent reports with its result.
    let diff = call["content"]
        .as_array()
        .and_then(|blocks| blocks.iter().find(|b| b["type"] == "diff"))
        .cloned()
        .unwrap_or(Value::Null);
    let name = call["name"].as_str().unwrap_or_default();
    let kind = call["kind"].as_str().unwrap_or_default();
    if args["type"] == "webSearch" || (kind == "search" && title.starts_with("Web search")) {
        let action = &args["action"];
        if action["type"] == "openPage" && action["url"].is_string() {
            return ("WebFetch".into(), json!({"url":action["url"]}));
        }
        let query = title
            .strip_prefix("Web search: ")
            .or_else(|| title.starts_with("Find in page").then_some(title.as_str()))
            .or_else(|| action["query"].as_str())
            .or_else(|| args["query"].as_str())
            .unwrap_or_default();
        return ("WebSearch".into(), json!({"query":query}));
    }
    if name == "exec_command" {
        match kind {
            "search" => {
                let pattern = text(&["pattern", "query"])
                    .filter(|q| !q.is_empty())
                    .unwrap_or_else(|| title.strip_prefix("Search for ").unwrap_or(&title).to_owned());
                return ("Grep".into(), json!({"pattern":pattern, "path":path}));
            }
            "read" if path.is_some() => return ("Read".into(), json!({"file_path":path})),
            _ => {
                let mut input = if args.is_object() { args.clone() } else { json!({}) };
                if !input["command"].is_string() {
                    input["command"] = json!(text(&["cmd"]).unwrap_or(title));
                }
                return (name.into(), input);
            }
        }
    }
    if kind == "other" && (args["agentThreadId"].is_string() || args["senderThreadId"].is_string()) {
        let prompt = text(&["prompt"]).unwrap_or(title);
        return (
            "Agent".into(),
            json!({"description":prompt.lines().next().unwrap_or_default(), "prompt":prompt, "model":args["model"]}),
        );
    }
    let path = diff["path"].as_str().map(str::to_owned).or(path);
    match (name, kind) {
        ("run_command", _) | ("", "execute") => {
            let mut input = json!({ "command": text(&["CommandLine", "command", "Command"]).unwrap_or(title) });
            if let Some(summary) = text(&["toolSummary", "description"]) {
                input["description"] = json!(summary);
            }
            ("Bash".into(), input)
        }
        ("read_file" | "view_file", _) | ("", "read") if path.is_some() => {
            let mut input = json!({ "file_path": path });
            if let Some(start) = number("StartLine") {
                input["offset"] = json!(start);
                if let Some(end) = number("EndLine") {
                    input["limit"] = json!(end.saturating_sub(start) + 1);
                }
            }
            ("Read".into(), input)
        }
        ("write_file" | "write_to_file", _) => {
            let content = text(&["Content", "CodeContent", "content"]).or(diff["newText"].as_str().map(str::to_owned));
            ("Write".into(), json!({ "file_path": path, "content": content.unwrap_or_default() }))
        }
        ("edit_file" | "replace_file_content", _) | ("", "edit") => {
            let old = text(&["Target", "TargetContent", "old_string"]).or(diff["oldText"].as_str().map(str::to_owned));
            let new = text(&["Replacement", "ReplacementContent", "new_string"])
                .or(diff["newText"].as_str().map(str::to_owned));
            match old {
                Some(old) => (
                    "Edit".into(),
                    json!({ "file_path": path, "old_string": old, "new_string": new.unwrap_or_default() }),
                ),
                None => ("Write".into(), json!({ "file_path": path, "content": new.unwrap_or_default() })),
            }
        }
        ("grep_search", _) | ("", "search") => {
            let pattern = text(&["Query", "Pattern", "pattern", "query"]).unwrap_or(title);
            let mut input = json!({ "pattern": pattern });
            if let Some(dir) = text(&["SearchPath", "SearchDirectory", "path"]).or(path) {
                input["path"] = json!(dir);
            }
            ("Grep".into(), input)
        }
        ("find_by_name" | "list_dir", _) => {
            let pattern = text(&["Pattern", "pattern"]).unwrap_or_else(|| "*".into());
            let dir = text(&["SearchDirectory", "DirectoryPath", "path"]).or(path);
            ("Glob".into(), json!({ "pattern": pattern, "path": dir }))
        }
        ("search_web", _) => ("WebSearch".into(), json!({ "query": text(&["query", "Query"]).unwrap_or(title) })),
        ("read_url_content", _) | ("", "fetch") => {
            ("WebFetch".into(), json!({ "url": text(&["Url", "url", "URL"]).unwrap_or(title) }))
        }
        ("ask_question", _) => {
            let questions: Vec<Value> = args
                .get("questions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|q| {
                    let question = q.get("question")?.as_str()?;
                    let options: Vec<Value> = q
                        .get("options")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|o| {
                            let label = o.as_str().or_else(|| o.get("label").and_then(Value::as_str))?;
                            Some(json!({ "label": label, "description": "" }))
                        })
                        .collect();
                    let multi = q
                        .get("is_multi_select")
                        .or_else(|| q.get("multiSelect"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Some(json!({ "question": question, "header": "", "options": options, "multiSelect": multi }))
                })
                .collect();
            ("AskUserQuestion".into(), json!({ "questions": questions }))
        }
        _ => {
            let name = if name.is_empty() { title } else { name.to_string() };
            let input = if args.is_object() { args.clone() } else { json!({}) };
            (name, input)
        }
    }
}

/// What a finished call printed or returned. A command's output drops Antigravity's header
/// (when it ran, its exit code) and the carriage returns of its terminal.
fn tool_output(call: &Value) -> String {
    let raw = &call["rawOutput"];
    let text = raw.as_str().map(str::to_owned).or_else(|| raw["output"].as_str().map(str::to_owned)).or_else(|| {
        let parts: Vec<&str> = call["content"]
            .as_array()?
            .iter()
            .filter_map(|block| (block["type"] == "content").then(|| block["content"]["text"].as_str()).flatten())
            .collect();
        (!parts.is_empty()).then(|| parts.join("\n"))
    });
    let text = text.unwrap_or_default().replace("\r\n", "\n");
    match text.split_once("\nCommand output:\n") {
        Some((header, output)) if header.contains("Command exited with code") => {
            let code = header.lines().find(|l| l.starts_with("Command exited with code")).unwrap_or_default();
            if code.contains("code 0") || code.is_empty() {
                output.trim_end().to_string()
            } else {
                format!("{}\n{}", output.trim_end(), code.trim_end_matches('.'))
            }
        }
        _ => text.trim_end().to_string(),
    }
}

/// Codex names each question independently and links the optional note by question ID.
/// Keep those wire keys for the reply, while showing just one Other field in the modal.
fn codex_questions(props: &serde_json::Map<String, Value>) -> Option<(Vec<ElicitedQuestion>, Value)> {
    let mut questions = Vec::new();
    let mut cards = Vec::new();
    let mut notes = std::collections::HashMap::new();
    for (key, spec) in props {
        let meta = &spec["_meta"]["codex"];
        if spec["type"] != "string" || meta["isSecret"] != false {
            return None;
        }
        if meta["role"] == "user_note" {
            notes.insert(meta["questionId"].as_str()?, key);
        }
    }
    for (key, spec) in props {
        let meta = &spec["_meta"]["codex"];
        if meta["role"] == "user_note" {
            continue;
        }
        let question = spec["title"].as_str()?;
        let other_key = notes.remove(key.as_str()).cloned();
        let mut options = Vec::new();
        let mut choices = Vec::new();
        for choice in spec["oneOf"].as_array().into_iter().flatten() {
            let value = choice["const"].as_str()?;
            if other_key.is_some() && value == "None of the above" {
                continue;
            }
            let label = choice["title"].as_str().unwrap_or(value);
            options.push((value.to_string(), label.to_string()));
            choices.push(json!({"label": label, "description": choice["description"].as_str().unwrap_or_default()}));
        }
        cards.push(json!({"question": question, "header": spec["description"].as_str().unwrap_or_default(),
            "multiSelect": false, "options": choices}));
        questions.push(ElicitedQuestion {
            codex_other: true,
            select_key: key.clone(),
            other_key,
            question: question.into(),
            options,
            multi: false,
        });
    }
    (!questions.is_empty() && notes.is_empty()).then(|| (questions, json!({"questions": cards})))
}

/// Recognize an ACP `elicitation/create` carrying Antigravity's `ask_question` tool (`q1`..`qN`
/// with optional `q{i}_other` free-form fields) and reshape it into Claude's `AskUserQuestion`
/// input so TJ's question modal answers it directly.
fn parse_question_elicitation(params: &Value) -> Option<(Vec<ElicitedQuestion>, Value)> {
    if !matches!(params.get("mode").and_then(Value::as_str), None | Some("form")) {
        return None;
    }
    let props = params.get("requestedSchema")?.get("properties")?.as_object()?;
    if props.is_empty() {
        return None;
    }
    if props.values().any(|spec| spec["_meta"]["codex"].is_object()) {
        return codex_questions(props);
    }
    let mut questions = Vec::new();
    let mut consumed = 0usize;
    for i in 1.. {
        let key = format!("q{i}");
        let Some(spec) = props.get(&key) else { break };
        consumed += 1;
        let title = spec.get("title").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_string();
        let (multi, options) = match spec.get("type").and_then(Value::as_str) {
            Some("array") => (true, schema_options(spec.get("items")?)?),
            Some("string") => (false, schema_options(spec).unwrap_or_default()),
            _ => return None,
        };
        let other_key = format!("q{i}_other");
        let other_key = match props.get(&other_key) {
            Some(other) if other.get("type").and_then(Value::as_str) == Some("string") => {
                consumed += 1;
                Some(other_key)
            }
            Some(_) => return None,
            None => None,
        };
        // A plain string without choices or a companion `_other` field could be an unrelated form.
        if options.is_empty() && other_key.is_none() {
            return None;
        }
        questions.push(ElicitedQuestion {
            codex_other: false,
            select_key: key,
            other_key,
            question: title,
            options,
            multi,
        });
    }
    if questions.is_empty() || consumed != props.len() {
        return None;
    }
    let input = json!({
        "questions": questions
            .iter()
            .map(|q| {
                json!({
                    "question": q.question,
                    "header": "",
                    "multiSelect": q.multi,
                    "options": q.options.iter().map(|(_, label)| json!({ "label": label, "description": "" })).collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>()
    });
    Some((questions, input))
}

/// `(const, title)` choices from a JSON Schema property (`oneOf` / `anyOf` / `enum`).
fn schema_options(spec: &Value) -> Option<Vec<(String, String)>> {
    if let Some(choices) = spec.get("oneOf").or_else(|| spec.get("anyOf")).and_then(Value::as_array) {
        return Some(
            choices
                .iter()
                .filter_map(|c| {
                    let value = c.get("const")?.as_str()?.to_string();
                    let label = c.get("title").and_then(Value::as_str).unwrap_or(&value).to_string();
                    Some((value, label))
                })
                .collect(),
        );
    }
    let values = spec.get("enum")?.as_array()?;
    let names = spec.get("enumNames").and_then(Value::as_array);
    Some(
        values
            .iter()
            .enumerate()
            .filter_map(|(i, v)| {
                let value = v.as_str()?.to_string();
                let label = names.and_then(|n| n.get(i)).and_then(Value::as_str).unwrap_or(&value).to_string();
                Some((value, label))
            })
            .collect(),
    )
}

/// Build the `elicitation/create` response for a user's answer to `ask_question`.
fn question_elicitation_reply(questions: &[ElicitedQuestion], decision: &Decision) -> Value {
    match decision {
        Decision::Answer { answers } => {
            let mut content = serde_json::Map::new();
            for q in questions {
                let Some(answer) = answers.get(&q.question).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                    continue;
                };
                if q.multi {
                    if let Some(consts) = match_multi_options(answer, &q.options) {
                        content.insert(q.select_key.clone(), json!(consts));
                    } else if let Some(other) = &q.other_key {
                        content.insert(other.clone(), json!(answer));
                    } else {
                        content.insert(q.select_key.clone(), json!([answer]));
                    }
                } else if let Some((value, _)) = q.options.iter().find(|(_, label)| label == answer) {
                    content.insert(q.select_key.clone(), json!(value));
                } else if let Some(other) = &q.other_key {
                    if q.codex_other {
                        content.insert(q.select_key.clone(), json!("None of the above"));
                    }
                    content.insert(other.clone(), json!(answer));
                } else {
                    content.insert(q.select_key.clone(), json!(answer));
                }
            }
            json!({ "action": "accept", "content": content })
        }
        Decision::Decline { .. } => json!({ "action": "decline" }),
        _ => json!({ "action": "cancel" }),
    }
}

/// Split a multi-select answer (`", "`-joined labels, in option order) back into each picked
/// option's `const` value. Matches against the known labels directly so labels containing `", "`
/// aren't split apart; returns `None` when the user typed an "Other" answer.
fn match_multi_options(answer: &str, options: &[(String, String)]) -> Option<Vec<String>> {
    fn go(rest: &str, options: &[(String, String)], picked: &mut Vec<String>) -> bool {
        for (i, (value, label)) in options.iter().enumerate() {
            if let Some(tail) = rest.strip_prefix(label.as_str()) {
                if tail.is_empty() {
                    picked.push(value.clone());
                    return true;
                }
                if let Some(next) = tail.strip_prefix(", ") {
                    picked.push(value.clone());
                    if go(next, &options[i + 1..], picked) {
                        return true;
                    }
                    picked.pop();
                }
            }
        }
        false
    }
    let mut picked = Vec::new();
    go(answer, options, &mut picked).then_some(picked)
}

/// Adapt an ACP `elicitation/create` payload to the snake_case shape `ElicitationCard::parse`
/// reads (`requested_schema`, `display_name`).
fn map_elicitation_input(params: &Value, agent_label: &str) -> Value {
    let mut input = if params.is_object() { params.clone() } else { json!({}) };
    if input.get("requested_schema").is_none()
        && let Some(schema) = params.get("requestedSchema")
    {
        input["requested_schema"] = schema.clone();
    }
    if input.get("display_name").is_none() && input.get("mcp_server_name").is_none() {
        let server = params
            .get("serverName")
            .or_else(|| params.get("_meta").and_then(|m| m.get("serverName")))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(agent_label);
        input["display_name"] = json!(server);
    }
    input
}

/// Build the `elicitation/create` response for a general form or URL elicitation.
fn general_elicitation_reply(decision: &Decision) -> Value {
    let (action, content) = match decision {
        Decision::Elicit { action, content } => (*action, content.clone()),
        Decision::Approve | Decision::ApproveForSession => (ElicitAction::Accept, None),
        Decision::Decline { .. } => (ElicitAction::Decline, None),
        _ => (ElicitAction::Cancel, None),
    };
    let mut answer = json!({ "action": action.name() });
    if let (ElicitAction::Accept, Some(content)) = (action, content) {
        answer["content"] = content;
    }
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The agent's side of a recorded session: each line it sent, in order.
    fn recorded(name: &str) -> Vec<Value> {
        let path = format!("{}/tests/fixtures/antigravity/{name}.jsonl", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn updates(messages: &[Value]) -> Vec<AgentEvent> {
        let mut parser = Parser::default();
        messages
            .iter()
            .filter(|m| m["method"] == "session/update")
            .flat_map(|m| parser.update(&m["params"]["update"]))
            .collect()
    }

    #[test]
    fn a_command_turn_reads_as_bash_then_text() {
        let events = updates(&recorded("command"));
        let started = events.iter().find_map(|e| match e {
            AgentEvent::ToolStarted { name, input, .. } => Some((name.clone(), input.clone())),
            _ => None,
        });
        assert_eq!(
            started,
            Some((
                "Bash".to_string(),
                json!({ "command": "ls src | head -3", "description": "List first three files in src" })
            ))
        );
        let output = events.iter().find_map(|e| match e {
            AgentEvent::ToolFinished { output, is_error: false, .. } => Some(output.clone()),
            _ => None,
        });
        assert_eq!(output.as_deref(), Some("activity.rs\nagent\nagent_icon.rs"));
        // One start per call although Antigravity repeats it in every update; one finish.
        let starts = events.iter().filter(|e| matches!(e, AgentEvent::ToolStarted { .. })).count();
        assert_eq!(starts, 2, "the command and the read");
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.starts_with("The project is a Rust package"), "{text}");
        assert_eq!(events.iter().filter(|e| matches!(e, AgentEvent::TextStarted)).count(), 1);
        assert!(events.contains(&AgentEvent::Title("Run Shell Command And Read Cargo.toml".into())));
        assert!(events.contains(&AgentEvent::Context { tokens: Some(11550), window: Some(1048576) }));
    }

    #[test]
    fn file_tools_read_as_read_write_and_edit() {
        let events = updates(&recorded("files"));
        let calls: Vec<(String, Value)> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ToolStarted { name, input, .. } => Some((name.clone(), input.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            vec![
                ("Read".to_string(), json!({ "file_path": "/tmp/agy-scratch/notes.txt" })),
                ("Write".to_string(), json!({ "file_path": "/tmp/agy-scratch/hello.txt", "content": "hi\n" })),
                (
                    "Edit".to_string(),
                    json!({ "file_path": "/tmp/agy-scratch/notes.txt", "old_string": "beta", "new_string": "BETA" })
                ),
            ]
        );
        let read = events.iter().find_map(|e| match e {
            AgentEvent::ToolFinished { output, .. } if output.contains("alpha") => Some(output.clone()),
            _ => None,
        });
        assert_eq!(read.as_deref(), Some("Showing lines 1-3 of 3\n1: alpha\n2: beta\n3: gamma"));
    }

    #[test]
    fn the_session_lists_models_with_their_thinking_levels() {
        let messages = recorded("command");
        let reply = messages.iter().find(|m| m["result"]["sessionId"].is_string()).unwrap();
        let catalog = Catalog::read(&reply["result"]);
        let choices = catalog.choices("Antigravity");
        assert_eq!(choices[0].value, "default");
        assert_eq!(choices[0].description, "Antigravity's default, Gemini 4 Neon");
        let neon = choices.iter().find(|c| c.value == "gemini-4-neon").unwrap();
        assert_eq!(neon.efforts, ["low", "medium", "high", "xhigh"]);
        let flash = choices.iter().find(|c| c.value == "gemini-3.8-flash").unwrap();
        assert_eq!(flash.efforts, ["low", "medium", "high"]);
        let oss = choices.iter().find(|c| c.value == "gpt-oss-120b-medium").unwrap();
        assert!(oss.efforts.is_empty(), "one id, no levels");
        assert!(catalog.config.contains("model") && catalog.config.contains(EFFORT_OPTION));
    }

    #[test]
    fn commands_are_listed() {
        let events = updates(&recorded("command"));
        let commands = events.iter().find_map(|e| match e {
            AgentEvent::Started { commands, .. } if !commands.is_empty() => Some(commands.clone()),
            _ => None,
        });
        let commands = commands.unwrap();
        assert!(commands.iter().any(|c| c.name == "compact"));
        assert!(commands.iter().any(|c| c.name == "plan"));
    }

    #[test]
    fn codex_appends_tj_instructions_and_honors_summary_setting() {
        let mut options = AcpOptions::codex(PathBuf::from("/project"));
        for enabled in [true, false] {
            options.eighty_twenty = enabled;
            let params = options.session_params();
            let prompt = &params["systemPrompt"];
            assert_eq!(prompt["mode"], "append");
            let text = prompt["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(super::super::claude::TJ_INSTRUCTIONS));
            assert_eq!(text.contains(crate::summary::INSTRUCTIONS), enabled);
        }
    }

    #[test]
    fn codex_questions_keep_choices_free_text_and_note_keys() {
        let mut params = json!({"mode":"form","requestedSchema":{"properties":{
            "fruit":{"type":"string","title":"Which fruit?", "description":"Fruit",
                "_meta":{"codex":{"isOther":true,"isSecret":false}},
                "oneOf":[{"const":"Pear","title":"Pear","description":"Fresh"},{"const":"None of the above"}]},
            "note":{"type":"string","_meta":{"codex":{"questionId":"fruit","role":"user_note","isSecret":false}}},
            "size":{"type":"string","title":"How many?","_meta":{"codex":{"isOther":false,"isSecret":false}}}
        }}});
        let (questions, input) = parse_question_elicitation(&params).unwrap();
        assert_eq!(questions.len(), 2);
        assert_eq!(input["questions"][0]["options"], json!([{"label":"Pear","description":"Fresh"}]));
        let reply = |fruit: &str| {
            question_elicitation_reply(
                &questions,
                &Decision::Answer {
                    answers: [("Which fruit?".into(), fruit.into()), ("How many?".into(), "Two".into())].into(),
                },
            )
        };
        assert_eq!(reply("Pear")["content"], json!({"fruit":"Pear","size":"Two"}));
        assert_eq!(reply("Apple")["content"], json!({"fruit":"None of the above","note":"Apple","size":"Two"}));
        params["requestedSchema"]["properties"]["size"]["_meta"]["codex"]["isSecret"] = json!(true);
        assert!(parse_question_elicitation(&params).is_none());
    }

    #[test]
    fn antigravity_turns_are_priced_on_the_picked_model() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = AcpOptions::antigravity(dir.path().to_owned());
        options.binary = "/bin/sh".into();
        options.permission_mode = PermissionMode::Ask;
        options.model = Some("gemini-4-carbon".into());
        options.args = vec!["-c".into(), r#"
            read -r init
            echo '{"id":1,"result":{}}'
            read -r new
            echo '{"id":2,"result":{"sessionId":"s","modes":{"currentModeId":"default"},"models":{"currentModelId":"gemini-4-neon-high","availableModels":[]}}}'
            read -r model
            echo '{"id":3,"result":{}}'
            read -r prompt
            echo '{"id":4,"result":{"stopReason":"end_turn","usage":{"inputTokens":1000,"outputTokens":1000,"cachedReadTokens":1000,"cachedWriteTokens":0,"totalTokens":3000}}}'
        "#.into()];
        let (session, events) = AcpSession::spawn(&options).unwrap();
        session.send_message("test", &[]).unwrap();
        let mut costs = Vec::new();
        smol::block_on(smol::future::or(
            async {
                while let Ok(event) = events.recv().await {
                    match event {
                        AgentEvent::CostEstimate(cost) => costs.push(cost),
                        AgentEvent::TurnFinished { .. } | AgentEvent::Exited { .. } => break,
                        _ => {}
                    }
                }
            },
            async {
                smol::Timer::after(Duration::from_secs(10)).await;
            },
        ));
        assert_eq!(costs.len(), 1);
        assert!((costs[0] - 0.0242).abs() < 1e-10, "{costs:?}");
    }

    #[test]
    fn codex_answer_starts_and_finishes_a_turn_without_another_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = AcpOptions::codex(dir.path().to_owned());
        options.binary = "/bin/sh".into();
        options.permission_mode = PermissionMode::Ask;
        options.args = vec!["-c".into(), r#"
            status() {
                echo '{"method":"session/update","params":{"sessionId":"'"$1"'","update":{"sessionUpdate":"session_info_update","_meta":{"codex":{"threadStatus":{"type":"'"$2"'"}}}}}}'
            }
            read -r init
            echo '{"id":1,"result":{}}'
            read -r new
            echo '{"id":2,"result":{"sessionId":"parent","modes":{"currentModeId":"read-only"}}}'
            read -r prompt
            status parent active
            echo '{"id":10,"method":"elicitation/create","params":{"sessionId":"parent","message":"Continue?","mode":"form","requestedSchema":{"type":"object","properties":{"question_0":{"type":"string","title":"Continue?","_meta":{"codex":{"isOther":false,"isSecret":false}}}}}}}'
            status parent idle
            echo '{"id":3,"result":{"stopReason":"end_turn","_meta":{"quota":{"model_usage":[{"model":"gpt-6.3-astra","token_count":{"inputTokens":1000,"cachedInputTokens":1000,"cacheWriteInputTokens":1000,"outputTokens":1000,"reasoningOutputTokens":500}}]}}}}'
            read -r answer
            status parent active
            status parent active
            status child idle
            echo '{"method":"session/update","params":{"sessionId":"parent","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done"}}}}'
            status parent idle
            status parent idle
        "#.into()];
        let (session, events) = AcpSession::spawn(&options).unwrap();
        session.send_message("test", &[]).unwrap();
        let mut question = None;
        let mut seen = Vec::new();
        smol::block_on(smol::future::or(
            async {
                while let Ok(event) = events.recv().await {
                    match event {
                        AgentEvent::PermissionRequested(request) => {
                            assert_eq!(request.tool_name, "AskUserQuestion");
                            question = Some(request);
                        }
                        AgentEvent::CostEstimate(cost) => {
                            assert!((cost - 0.0584).abs() < 1e-10);
                            seen.push("estimate");
                        }
                        AgentEvent::TurnStarted => seen.push("start"),
                        AgentEvent::TextDelta(text) if text == "Done" => seen.push("reply"),
                        AgentEvent::TurnFinished { is_error: false, .. } => {
                            seen.push("finish");
                            if let Some(request) = question.take() {
                                session
                                    .respond(
                                        &request,
                                        Decision::Answer { answers: [("Continue?".into(), "Yes".into())].into() },
                                    )
                                    .unwrap();
                            }
                        }
                        AgentEvent::Exited { .. } => break,
                        _ => {}
                    }
                }
            },
            async {
                smol::Timer::after(Duration::from_secs(5)).await;
                panic!("timed out waiting for the follow-up");
            },
        ));
        assert_eq!(seen, ["estimate", "finish", "start", "reply", "finish"]);
    }

    #[test]
    fn codex_resume_applies_mode_model_and_effort_before_prompt_and_forwards_approval() {
        // A scripted ACP peer records requests and asks for approval even in Full access.
        let dir = tempfile::tempdir().unwrap();
        let mut options = AcpOptions::codex(dir.path().to_owned());
        options.binary = "/bin/sh".into();
        options.args = vec!["-c".into(), r#"
            reply() {
                IFS= read -r line || exit 1
                printf '%s\n' "$line" >> requests
                printf '{"id":%s,"result":%s}\n' "$1" "$2"
            }
            reply 1 '{"agentCapabilities":{"sessionCapabilities":{"resume":{}}}}'
            reply 2 '{"modes":{"currentModeId":"read-only"},"configOptions":[{"id":"model"},{"id":"reasoning_effort"}]}'
            reply 3 '{}'
            reply 4 '{}'
            reply 5 '{}'
            IFS= read -r line || exit 1
            printf '%s\n' "$line" >> requests
            echo '{"id":"approval","method":"session/request_permission","params":{"options":[{"kind":"allow_once","optionId":"yes"},{"kind":"reject_once","optionId":"no"}],"toolCall":{"toolCallId":"test","kind":"execute","title":"example"}}}'
            IFS= read -r line || exit 1
            printf '%s\n' "$line" >> requests
            echo '{"id":6,"result":{"stopReason":"end_turn"}}'
        "#.into()];
        options.resume = Some("saved".into());
        options.permission_mode = PermissionMode::FullAccess;
        options.model = Some("gpt-a".into());
        options.effort = Some("high".into());
        let (session, events) = AcpSession::spawn(&options).unwrap();
        session.send_message("test", &[]).unwrap();
        let mut asked = false;
        loop {
            let event = smol::block_on(smol::future::or(async { events.recv().await.unwrap() }, async {
                smol::Timer::after(Duration::from_secs(5)).await;
                panic!("timed out waiting for ACP");
            }));
            match event {
                AgentEvent::PermissionRequested(request) => {
                    asked = true;
                    session.respond(&request, Decision::Decline { feedback: None }).unwrap();
                }
                AgentEvent::TurnFinished { is_error: false, .. } => break,
                AgentEvent::Exited { .. } | AgentEvent::Error(_) => panic!("{event:?}"),
                _ => {}
            }
        }
        assert!(asked);
        let messages: Vec<Value> = std::fs::read_to_string(dir.path().join("requests"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(messages[1]["method"], "session/resume");
        assert_eq!(messages[1]["params"]["sessionId"], "saved");
        assert_eq!(messages[2]["params"]["modeId"], "agent-full-access");
        assert_eq!(messages[3]["params"]["configId"], "model");
        assert_eq!(messages[3]["params"]["value"], "gpt-a");
        assert_eq!(messages[4]["params"]["configId"], "reasoning_effort");
        assert_eq!(messages[4]["params"]["value"], "high");
        assert_eq!(messages[5]["method"], "session/prompt");
        assert_eq!(messages[6]["result"]["outcome"]["optionId"], "no");
    }

    #[test]
    fn codex_options_and_session_catalog_use_reasoning_effort() {
        let mut reply = json!({"configOptions":[
            {"id":"model", "currentValue":"gpt-a","options":[{"value":"gpt-a"},{"value":"gpt-b"}]},
            {"id":"reasoning_effort","currentValue":"low","options":[{"value":"low"},{"value":"high"}]}
        ]});
        let catalog = Catalog::read(&reply);
        assert_eq!(catalog.current_effort.as_deref(), Some("low"));
        assert_eq!(catalog.choices("Codex")[0].efforts, ["low", "high"]);
        assert!(catalog.choices("Codex")[2].efforts.is_empty());
        reply["models"] = json!({"availableModels":[{"modelId":"gpt-a[low]"},{"modelId":"gpt-b[xhigh]"}]});
        let models = Catalog::read(&reply).choices("Codex");
        assert_eq!(models[1].efforts, ["low"]);
        assert_eq!(models[2].efforts, ["xhigh"]);
    }

    #[test]
    fn codex_named_commands_keep_their_search_and_read_titles() {
        let call = |kind: &str, title: &str| json!({"name":"exec_command", "kind":kind, "title":title});
        let (name, input) = map_tool(&call("search", "Search for 'guardian' in src"));
        assert_eq!(name, "Grep");
        assert_eq!(input["pattern"], "'guardian' in src");
        let mut read = call("read", "Read file 'src/main.rs'");
        read["locations"] = json!([{"path":"src/main.rs"}]);
        assert_eq!(map_tool(&read), ("Read".into(), json!({"file_path":"src/main.rs"})));
        assert_eq!(map_tool(&call("execute", "cargo test")).1["command"], "cargo test");
    }

    #[test]
    fn codex_web_search_updates_the_existing_card_with_the_final_query() {
        let mut parser = Parser::default();
        let start = parser.update(&json!({"sessionUpdate":"tool_call","toolCallId":"w","kind":"search",
            "title":"Web search","rawInput":{"type":"webSearch","query":""}}));
        assert!(matches!(&start[..], [AgentEvent::ToolStarted{name,..}] if name == "WebSearch"));
        let done = parser.update(&json!({"sessionUpdate":"tool_call_update","toolCallId":"w",
            "status":"completed","title":"Web search: guardian review",
            "rawInput":{"type":"webSearch","query":""}}));
        assert!(matches!(&done[..], [AgentEvent::ToolUpdated{id,input,..},AgentEvent::ToolFinished{..}]
            if id=="w" && input["query"]=="guardian review"));
    }

    #[test]
    fn codex_tool_cards_keep_command_output_each_file_and_agent_prompt() {
        let mut parser = Parser::default();
        let events = parser.update(&json!({"sessionUpdate":"tool_call","toolCallId":"cmd","kind":"execute","rawInput":{"command":"cargo test"}}));
        assert!(
            matches!(&events[0],AgentEvent::ToolStarted{name,input,..} if name=="Bash" && input["command"]=="cargo test")
        );
        for data in ["one", " two"] {
            parser.update(&json!({"sessionUpdate":"tool_call_update","toolCallId":"cmd","_meta":{"terminal_output_delta":{"data":data}}}));
        }
        let done = parser.update(&json!({"sessionUpdate":"tool_call_update","toolCallId":"cmd","status":"failed"}));
        assert!(matches!(&done[0],AgentEvent::ToolFinished{output,is_error:true,..} if output=="one two"));
        let edits = parser.update(&json!({"sessionUpdate":"tool_call","toolCallId":"edit","kind":"edit","content":[
            {"type":"diff","path":"a","oldText":"old","newText":"new"},
            {"type":"diff","path":"b","oldText":null,"newText":"added"}
        ]}));
        assert!(matches!(&edits[0],AgentEvent::ToolStarted{name,input,..} if name=="Edit" && input["file_path"]=="a"));
        assert!(matches!(&edits[1],AgentEvent::ToolStarted{name,input,..} if name=="Write" && input["file_path"]=="b"));
        assert_eq!(
            parser.update(&json!({"sessionUpdate":"tool_call_update","toolCallId":"edit","status":"completed"})).len(),
            2
        );
        let (name, input) = map_tool(
            &json!({"kind":"other","title":"spawnAgent","rawInput":{"senderThreadId":"t","prompt":"Check tests"}}),
        );
        assert_eq!(name, "Agent");
        assert_eq!(input["description"], "Check tests");
    }

    #[test]
    #[ignore = "requires a signed-in Codex adapter and uses two short turns"]
    fn live_codex_resume() {
        let dir = tempfile::tempdir().unwrap();
        let mut options = AcpOptions::codex(dir.path().to_owned());
        let choices = codex_models(dir.path()).unwrap();
        let selected = choices.iter().skip(1).find(|m| !m.efforts.is_empty()).unwrap();
        options.model = Some(selected.value.clone());
        options.effort = selected.efforts.first().cloned();
        options.permission_mode = PermissionMode::Ask;
        for prompt in [
            "Remember the word marigold. Reply only OK. Use no tools.",
            "Which word did I ask you to remember? Reply only with the word. Use no tools.",
        ] {
            let (session, events) = AcpSession::spawn(&options).unwrap();
            session.send_message(prompt, &[]).unwrap();
            let mut id = None;
            let mut answer = String::new();
            loop {
                match events.recv_blocking().unwrap() {
                    AgentEvent::SessionInfo { session_id, .. } => id = Some(session_id),
                    AgentEvent::TextDelta(t) => answer.push_str(&t),
                    AgentEvent::TurnFinished { is_error, error, .. } => {
                        assert!(!is_error, "{error:?}");
                        break;
                    }
                    AgentEvent::Error(err) => panic!("{err}"),
                    AgentEvent::Exited { .. } | AgentEvent::PermissionRequested(_) => panic!("unexpected stop"),
                    _ => {}
                }
            }
            assert!(id.is_some());
            if options.resume.is_some() {
                assert_eq!(options.resume, id);
                assert!(answer.to_lowercase().contains("marigold"));
            }
            options.resume = id;
        }
    }

    #[test]
    fn codex_weekly_only_does_not_treat_empty_credits_as_a_limit() {
        let windows = codex_windows(&json!({"pools": [
            {"poolId":"codex", "meters":[{"meterId":"primary","usedPercent":0,
                "window":"P7D","resetsAt":"2026-12-18T22:39:49.000Z"}]},
            {"poolId":"credits","state":"exhausted","meters":[{"meterId":"balance","remaining":0}]}
        ]}))
        .unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].id, "seven_day");
        assert_eq!(windows[0].utilization, 0.0);
        assert_eq!(windows[0].resets_at, Some(1797633589));
    }

    #[test]
    fn codex_keeps_scoped_and_account_limits_separate() {
        let windows = codex_windows(&json!({"pools":[
            {"poolId":"codex","meters":[{"window":"PT5H","usedPercent":25},{"window":"P7D","usedPercent":50}]},
            {"poolId":"other","label":"Other model","meters":[{"window":"P7D","usedPercent":12.5}]}
        ]}))
        .unwrap();
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].id, "five_hour");
        assert_eq!(windows[0].utilization, 0.25);
        assert_eq!(windows[1].id, "seven_day");
        assert_eq!(windows[2].id, "seven_day:other");
        assert_eq!(windows[2].utilization, 0.125);
        assert!(crate::usage::shown(&windows[2]));
        assert_eq!(crate::usage::label(&windows[2]), "Weekly · Other model");
        assert!(codex_windows(&json!({})).is_err());
    }

    #[test]
    #[ignore = "requires codex-acp and a signed-in account with usage limits"]
    fn live_codex_usage_without_prompt() {
        let windows = codex_usage(&std::env::current_dir().unwrap()).unwrap();
        assert!(!windows.is_empty());
        assert!(windows.iter().all(|w| (0.0..=1.0).contains(&w.utilization)));
    }

    #[test]
    fn usage_reads_each_groups_limits() {
        let path = format!("{}/tests/fixtures/antigravity/usage.json", env!("CARGO_MANIFEST_DIR"));
        let reply: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let windows = quota_windows(&reply["command"]["data"]);
        let ids: Vec<&str> = windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(
            ids,
            ["seven_day:Gemini", "five_hour:Gemini", "seven_day:Claude and GPT", "five_hour:Claude and GPT"]
        );
        let gemini = &windows[0];
        assert!(gemini.utilization > 0.0 && gemini.utilization < 0.05, "{}", gemini.utilization);
        assert!(gemini.resets_at.is_some());
        assert!(windows.iter().all(|w| w.always_shown && crate::usage::shown(w)));
        // The untouched group: nothing used, no reset time.
        assert_eq!((windows[2].utilization, windows[2].resets_at), (0.0, None));
        assert_eq!(crate::usage::label(&windows[1]), "5-hour · Gemini");
        assert_eq!(crate::usage::label(&windows[2]), "Weekly · Claude and GPT");
    }

    #[test]
    fn a_failed_command_keeps_its_exit_code() {
        let call = json!({ "rawOutput": { "output": "Created At: x\nCommand exited with code 2.\n\nCommand output:\nnope\r\n" } });
        assert_eq!(tool_output(&call), "nope\nCommand exited with code 2");
    }

    #[test]
    fn answers_pick_the_offered_option() {
        let options = vec![
            json!({ "optionId": "allow", "kind": "allow_once" }),
            json!({ "optionId": "deny", "kind": "reject_once" }),
        ];
        assert_eq!(pick(&options, &["allow_always", "allow_once"]).as_deref(), Some("allow"));
        assert_eq!(pick(&options, &["reject_once"]).as_deref(), Some("deny"));
        assert_eq!(pick(&options, &["allow_always"]), None);
    }

    #[test]
    fn stop_reasons() {
        let took = Duration::from_millis(5);
        let ok = turn_finished("A", Ok(json!({ "stopReason": "end_turn" })), took);
        assert!(matches!(ok, AgentEvent::TurnFinished { is_error: false, duration_ms: Some(5), .. }));
        let cancelled = turn_finished("A", Ok(json!({ "stopReason": "cancelled" })), took);
        assert!(matches!(cancelled, AgentEvent::TurnFinished { is_error: false, .. }));
        let failed = turn_finished("A", Err("quota".into()), took);
        assert!(matches!(failed, AgentEvent::TurnFinished { is_error: true, error: Some(e), .. } if e == "quota"));
    }

    #[test]
    fn only_codex_prefers_the_installed_cli_and_respects_overrides() {
        let dir = std::env::temp_dir().join(format!("tj-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let cli = dir.join("codex");
        let codex = AcpOptions::codex(dir.clone());
        let path = dir.as_os_str();
        std::fs::write(&cli, "").unwrap();
        assert_eq!(codex.command(path, None).get_envs().count(), 0);
        std::fs::remove_file(&cli).unwrap();
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &cli).unwrap();
        assert_eq!(
            codex.command(path, None).get_envs().collect::<Vec<_>>(),
            [("CODEX_PATH".as_ref(), Some(cli.as_os_str()))]
        );
        assert_eq!(codex.command(path, Some("/custom/codex".as_ref())).get_envs().count(), 0);
        assert_eq!(AcpOptions::antigravity(dir.clone()).command(path, None).get_envs().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn codex_cli_detection_checks_path_and_codex_path_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().as_os_str();
        assert!(!codex_cli_available_with(Some(path), None));
        let cli = dir.path().join("codex");
        std::fs::write(&cli, "").unwrap();
        assert!(!codex_cli_available_with(Some(path), None), "non-executable file is ignored");
        std::fs::remove_file(&cli).unwrap();
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &cli).unwrap();
        assert!(codex_cli_available_with(Some(path), None));

        let custom = dir.path().join("custom-codex");
        assert!(!codex_cli_available_with(None, Some(custom.as_os_str())));
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &custom).unwrap();
        assert!(codex_cli_available_with(None, Some(custom.as_os_str())));
        assert!(codex_cli_available_with(Some(path), Some("custom-codex".as_ref())));
    }

    #[test]
    fn codex_uses_its_adapter_and_offers_each_builtin_mode_once() {
        let options = AcpOptions::codex(PathBuf::from("/project"));
        assert_eq!(options.agent, AgentKind::Codex);
        assert_eq!(options.binary, Path::new("codex-acp"));
        assert!(options.args.is_empty());
        let modes = ModeChoice::defaults(options.agent);
        assert_eq!(
            modes.iter().map(|choice| choice.mode).collect::<Vec<_>>(),
            [PermissionMode::Ask, PermissionMode::AcceptEdits, PermissionMode::Auto, PermissionMode::FullAccess]
        );
    }

    #[test]
    fn the_session_lists_its_modes_and_full_access() {
        let messages = recorded("command");
        let reply = messages.iter().find(|m| m["result"]["sessionId"].is_string()).unwrap();
        let modes = mode_choices(&reply["result"]["modes"], "Antigravity");
        let names: Vec<(PermissionMode, &str)> = modes.iter().map(|m| (m.mode, m.name.as_str())).collect();
        assert_eq!(
            names,
            [
                (PermissionMode::Ask, "Default"),
                (PermissionMode::AcceptEdits, "Accept edits"),
                (PermissionMode::Auto, "Auto"),
                (PermissionMode::Plan, "Plan"),
                (PermissionMode::FullAccess, "Full access"),
            ]
        );
        assert!(modes[2].description.contains("safe commands"));
        // What's shown before a session starts is the same list.
        assert_eq!(antigravity_modes(), modes);
    }

    /// As codex-acp 2.16.1 lists them. An id TJ doesn't know would drop its mode from the menu.
    #[test]
    fn every_codex_mode_is_offered() {
        let modes = json!({"availableModes": [{"id":"read-only"}, {"id":"workspace-write"}, {"id":"agent"},
            {"id":"agent-full-access"}]});
        let offered: Vec<_> = mode_choices(&modes, "Codex").into_iter().map(|m| m.mode).collect();
        let expected =
            [PermissionMode::Ask, PermissionMode::AcceptEdits, PermissionMode::Auto, PermissionMode::FullAccess];
        assert_eq!(offered, expected);
        let before: Vec<_> = ModeChoice::defaults(AgentKind::Codex).into_iter().map(|m| m.mode).collect();
        assert_eq!(before, expected);
    }

    #[test]
    fn modes_map_both_ways() {
        for mode in [PermissionMode::Ask, PermissionMode::AcceptEdits, PermissionMode::Auto, PermissionMode::Plan] {
            assert_eq!(mode_from_id(mode_id(mode)), Some(mode));
        }
        assert_eq!(mode_id(PermissionMode::FullAccess), "auto");
    }

    #[test]
    fn ask_question_elicitation_maps_to_question_card_and_answers_back() {
        let params = json!({
            "sessionId": "s1",
            "toolCallId": "call_1",
            "mode": "form",
            "message": "The agent has 2 questions.",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "q1": {
                        "type": "string",
                        "title": "Which fruit?",
                        "oneOf": [
                            { "const": "1", "title": "Apple" },
                            { "const": "2", "title": "Pear" }
                        ]
                    },
                    "q1_other": {
                        "type": "string",
                        "title": "Other",
                        "description": "Optional free-form answer to: Which fruit?"
                    },
                    "q2": {
                        "type": "array",
                        "title": "Which fixes?",
                        "items": {
                            "anyOf": [
                                { "const": "1", "title": "Fixes (hover, width, guard)" },
                                { "const": "2", "title": "Docs" },
                                { "const": "3", "title": "Tests (unit, integration)" }
                            ]
                        }
                    },
                    "q2_other": {
                        "type": "string",
                        "title": "Other",
                        "description": "Optional free-form answer to: Which fixes?"
                    }
                }
            }
        });
        let (questions, input) = parse_question_elicitation(&params).expect("recognized as AskUserQuestion");
        assert_eq!(input["questions"][0]["question"], "Which fruit?");
        assert_eq!(input["questions"][0]["multiSelect"], false);
        assert_eq!(input["questions"][0]["options"][1]["label"], "Pear");
        assert_eq!(input["questions"][1]["question"], "Which fixes?");
        assert_eq!(input["questions"][1]["multiSelect"], true);

        // Picked options (including multi-select labels that contain commas).
        let picked = Decision::Answer {
            answers: std::collections::BTreeMap::from([
                ("Which fruit?".into(), "Pear".into()),
                ("Which fixes?".into(), "Fixes (hover, width, guard), Tests (unit, integration)".into()),
            ]),
        };
        assert_eq!(
            question_elicitation_reply(&questions, &picked),
            json!({ "action": "accept", "content": { "q1": "2", "q2": ["1", "3"] } })
        );

        // Free-form "Other" answers go to the companion `_other` fields.
        let other = Decision::Answer {
            answers: std::collections::BTreeMap::from([
                ("Which fruit?".into(), "Mango".into()),
                ("Which fixes?".into(), "Skip for now".into()),
            ]),
        };
        assert_eq!(
            question_elicitation_reply(&questions, &other),
            json!({ "action": "accept", "content": { "q1_other": "Mango", "q2_other": "Skip for now" } })
        );

        assert_eq!(
            question_elicitation_reply(&questions, &Decision::Decline { feedback: None }),
            json!({ "action": "decline" })
        );
        assert_eq!(question_elicitation_reply(&questions, &Decision::Cancel), json!({ "action": "cancel" }));
    }

    #[test]
    fn non_question_elicitation_maps_to_elicitation_card() {
        let form = json!({
            "mode": "form",
            "message": "Confirm deployment",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "env": { "type": "string", "enum": ["staging", "prod"] }
                },
                "required": ["env"]
            }
        });
        assert!(parse_question_elicitation(&form).is_none());
        let mapped = map_elicitation_input(&form, "Antigravity");
        assert_eq!(mapped["display_name"], "Antigravity");
        assert_eq!(mapped["requested_schema"]["required"][0], "env");

        let url = json!({ "mode": "url", "url": "https://example.com/auth", "message": "Sign in" });
        assert!(parse_question_elicitation(&url).is_none());

        assert_eq!(
            general_elicitation_reply(&Decision::Elicit {
                action: ElicitAction::Accept,
                content: Some(json!({ "env": "staging" })),
            }),
            json!({ "action": "accept", "content": { "env": "staging" } })
        );
        assert_eq!(
            general_elicitation_reply(&Decision::Elicit { action: ElicitAction::Decline, content: None }),
            json!({ "action": "decline" })
        );
        assert_eq!(general_elicitation_reply(&Decision::Cancel), json!({ "action": "cancel" }));
    }

    #[test]
    fn ask_question_tool_call_maps_to_ask_user_question() {
        let call = json!({
            "name": "ask_question",
            "args": {
                "questions": [{
                    "question": "Which fruit?",
                    "options": ["Apple", "Pear"],
                    "is_multi_select": false
                }]
            }
        });
        let (name, input) = map_tool(&call);
        assert_eq!(name, "AskUserQuestion");
        assert_eq!(input["questions"][0]["question"], "Which fruit?");
        assert_eq!(input["questions"][0]["options"][0]["label"], "Apple");
        assert_eq!(input["questions"][0]["multiSelect"], false);
    }

    /// Runs the real `agy` (signed in) and answers its `ask_question` through TJ's question format:
    /// `cargo test -- --ignored live_antigravity_question_is_answered`.
    #[test]
    #[ignore]
    fn live_antigravity_question_is_answered() {
        let dir = std::env::temp_dir().join(format!("tj-acp-question-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut options = AcpOptions::antigravity(dir.clone());
        options.model = Some("gemini-3.8-flash".into());
        options.effort = Some("low".into());
        // Even in Full access, ask_question must still prompt the user rather than auto-approving.
        options.permission_mode = PermissionMode::FullAccess;
        options.eighty_twenty = false;
        let (session, events) = AcpSession::spawn(&options).unwrap();
        session
            .send_message(
                "Use the ask_question tool to ask me which fruit I prefer, with the options Apple and Pear. Then reply with only the fruit I chose.",
                &[],
            )
            .unwrap();
        let (mut asked, mut reply) = (false, String::new());
        let deadline = Instant::now() + Duration::from_secs(180);
        while Instant::now() < deadline {
            let Ok(event) = smol::block_on(async {
                smol::future::or(async { events.recv().await.map_err(|_| ()) }, async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    Err(())
                })
                .await
            }) else {
                continue;
            };
            match event {
                AgentEvent::PermissionRequested(request) if request.tool_name == "AskUserQuestion" => {
                    asked = true;
                    let question = request.input["questions"][0]["question"].as_str().unwrap().to_string();
                    let answers = std::collections::BTreeMap::from([(question, "Pear".to_string())]);
                    session.respond(&request, Decision::Answer { answers }).unwrap();
                }
                AgentEvent::TextDelta(t) => reply.push_str(&t),
                AgentEvent::TurnFinished { is_error, error, .. } => {
                    assert!(!is_error, "{error:?}");
                    break;
                }
                AgentEvent::Exited { stderr, .. } => panic!("agy exited: {stderr}"),
                AgentEvent::Error(err) => panic!("{err}"),
                _ => {}
            }
        }
        assert!(asked, "expected AskUserQuestion via ACP elicitation/create");
        assert!(reply.contains("Pear"), "expected Pear in reply: {reply}");
        drop(session);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Runs the real `agy` (signed in) on a cheap model: `cargo test -- --ignored live_antigravity`.
    /// It saves one conversation in Antigravity's history.
    #[test]
    #[ignore]
    fn live_antigravity_runs_a_turn_and_asks_first() {
        let dir = std::env::temp_dir().join(format!("tj-acp-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut options = AcpOptions::antigravity(dir.clone());
        options.model = Some("gemini-3.8-flash".into());
        options.effort = Some("low".into());
        options.eighty_twenty = false;
        let (session, events) = AcpSession::spawn(&options).unwrap();
        session
            .send_message("Run the shell command `echo tj-live-ok` and then reply with one word: done.", &[])
            .unwrap();
        let (mut asked, mut output, mut session_id, mut usage) = (false, String::new(), None, Vec::new());
        let deadline = Instant::now() + Duration::from_secs(180);
        while Instant::now() < deadline {
            let Ok(event) = smol::block_on(async {
                smol::future::or(async { events.recv().await.map_err(|_| ()) }, async {
                    smol::Timer::after(Duration::from_secs(5)).await;
                    Err(())
                })
                .await
            }) else {
                continue;
            };
            match event {
                AgentEvent::SessionInfo { session_id: id, .. } => session_id = Some(id),
                AgentEvent::PermissionRequested(request) => {
                    assert_eq!(request.tool_name, "Bash");
                    asked = true;
                    session.respond(&request, Decision::Approve).unwrap();
                }
                AgentEvent::ToolFinished { output: out, .. } => output = out,
                AgentEvent::Usage { windows, .. } => usage = windows,
                AgentEvent::TurnFinished { is_error, error, .. } => {
                    assert!(!is_error, "{error:?}");
                    break;
                }
                AgentEvent::Exited { stderr, .. } => panic!("agy exited: {stderr}"),
                AgentEvent::Error(err) => panic!("{err}"),
                _ => {}
            }
        }
        assert!(session_id.is_some());
        assert!(asked, "Ask mode asks before a command");
        assert!(output.contains("tj-live-ok"), "{output}");
        // The quota is read after the turn, while the session runs.
        let deadline = Instant::now() + Duration::from_secs(30);
        while usage.is_empty() && Instant::now() < deadline {
            if let Ok(AgentEvent::Usage { windows, .. }) = events.recv_blocking() {
                usage = windows;
            }
        }
        assert!(usage.iter().any(|w| w.id == "five_hour:Gemini"), "{usage:?}");
        drop(session);
        let _ = std::fs::remove_dir_all(dir);
    }
}

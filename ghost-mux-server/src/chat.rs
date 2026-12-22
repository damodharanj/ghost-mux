//! Agent chat sessions.
//!
//! A chat runs a coding agent headless and talks to it over the agent's own
//! structured protocol instead of a terminal:
//!
//! - **Claude Code**: `claude --input-format stream-json --output-format stream-json`
//!   with `--permission-prompt-tool stdio`, the control protocol the Claude Agent
//!   SDK speaks.
//! - **Antigravity** (`agy acp`): the Agent Client Protocol, JSON-RPC 2.0 over stdio.
//! - **Pi** (`pi --mode rpc`): Pi's JSONL command/event protocol.
//!
//! Each protocol is translated into one event vocabulary that the web client
//! renders (`user`, `text`, `thinking`, `tool`, `permission`, `permission_done`,
//! `plan`, `turn_end`, `info`, `error`, `exit`). Events are kept in a log with
//! increasing `seq` numbers, so any number of viewers can follow a chat and a
//! viewer that reconnects resumes where it left off.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::sessions::{Attention, EventBus, CLOSE_TERMINATED, HEARTBEAT};
use crate::ws::{Incoming, WsConn, WsReader};

/// Events kept per chat for replay.
const MAX_EVENTS: usize = 20_000;
/// Longest tool output kept per event.
const MAX_OUTPUT_CHARS: usize = 16 * 1024;
/// Most events sent to a viewer in one frame.
const MAX_BATCH: usize = 500;
/// Lines of the agent's stderr kept to explain an early exit.
const STDERR_LINES: usize = 30;

// --- Agents --------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Agent {
    Claude,
    Antigravity,
    Pi,
}

impl Agent {
    pub const ALL: [Agent; 3] = [Agent::Claude, Agent::Antigravity, Agent::Pi];

    pub fn id(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Antigravity => "agy",
            Agent::Pi => "pi",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Antigravity => "Antigravity",
            Agent::Pi => "Pi",
        }
    }

    pub fn parse(name: &str) -> Option<Agent> {
        match name.trim().to_lowercase().as_str() {
            "claude" | "claude-code" | "claude_code" => Some(Agent::Claude),
            "agy" | "antigravity" => Some(Agent::Antigravity),
            "pi" | "pi-coding-agent" => Some(Agent::Pi),
            _ => None,
        }
    }

    fn program(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Antigravity => "agy",
            Agent::Pi => "pi",
        }
    }

    /// Environment variable that names the agent's executable explicitly.
    fn program_env(self) -> &'static str {
        match self {
            Agent::Claude => "GHOST_MUX_CLAUDE_BIN",
            Agent::Antigravity => "GHOST_MUX_AGY_BIN",
            Agent::Pi => "GHOST_MUX_PI_BIN",
        }
    }

    /// Arguments that put the agent in its headless protocol mode.
    fn protocol_args(self, mode: Option<&str>, resume: Option<&str>, new_session: Option<&str>) -> Vec<String> {
        let mut args: Vec<String> = match self {
            Agent::Claude => [
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--permission-prompt-tool",
                "stdio",
                // Its multiple-choice dialog has no counterpart here yet; without
                // it Claude asks in plain text, which the chat shows fine.
                "--disallowedTools",
                "AskUserQuestion",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            Agent::Antigravity => vec!["acp".to_string()],
            Agent::Pi => vec!["--mode".to_string(), "rpc".to_string()],
        };
        match self {
            Agent::Claude => {
                if let Some(mode) = mode.filter(|m| CLAUDE_MODES.iter().any(|(id, _)| id == m)) {
                    args.extend(["--permission-mode".to_string(), mode.to_string()]);
                }
                if let Some(id) = resume {
                    args.extend(["--resume".to_string(), id.to_string()]);
                } else if let Some(id) = new_session {
                    // Known from the start, so the terminal can take the session over.
                    args.extend(["--session-id".to_string(), id.to_string()]);
                }
            }
            Agent::Pi => {
                if let Some(id) = resume {
                    args.extend(["--session".to_string(), id.to_string()]);
                }
            }
            // ACP resumes with `session/load` and sets modes with `session/set_mode`.
            Agent::Antigravity => {}
        }
        args
    }

    /// Arguments for the agent's own interactive UI, continuing `session`.
    /// `started`: the agent has saved the session (Claude writes nothing until the first turn).
    pub fn terminal_args(self, session: &str, mode: Option<&str>, started: bool) -> Vec<String> {
        match self {
            Agent::Claude => {
                let flag = if started { "--resume" } else { "--session-id" };
                let mut args = vec![flag.to_string(), session.to_string()];
                if let Some(mode) = mode.filter(|m| *m != "default") {
                    args.extend(["--permission-mode".to_string(), mode.to_string()]);
                }
                args
            }
            Agent::Antigravity => {
                let mut args = vec!["--conversation".to_string(), session.to_string()];
                if let Some(mode) = mode.filter(|m| *m != "default") {
                    args.extend(["--mode".to_string(), mode.to_string()]);
                }
                args
            }
            // Creates the session if nothing was said yet.
            Agent::Pi => vec!["--session-id".to_string(), session.to_string()],
        }
    }

    /// Where the executable is, if it is installed.
    pub fn locate(self) -> Option<PathBuf> {
        if let Some(path) = std::env::var_os(self.program_env()).filter(|p| !p.is_empty()) {
            return Some(PathBuf::from(path));
        }
        find_program(self.program())
    }
}

const CLAUDE_MODES: &[(&str, &str)] = &[
    ("default", "Ask before edits"),
    ("acceptEdits", "Accept edits"),
    ("plan", "Plan only"),
];

/// Looks for a program on PATH and in the places agent installers use, since a
/// server started by launchd or a desktop bundle often has a bare PATH.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home = PathBuf::from(home);
        for rel in [".local/bin", ".claude/local", ".npm-global/bin", ".bun/bin", ".volta/bin"] {
            dirs.push(home.join(rel));
        }
    }
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].iter().map(PathBuf::from));
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), format!("{name}.cmd"), name.to_string()]
    } else {
        vec![name.to_string()]
    };
    dirs.iter()
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
        .find(|candidate| candidate.is_file())
}

pub fn agents_info() -> Value {
    Value::Array(
        Agent::ALL
            .iter()
            .map(|agent| {
                let path = agent.locate();
                json!({
                    "id": agent.id(),
                    "label": agent.label(),
                    "available": path.is_some(),
                    "path": path.map(|p| p.to_string_lossy().to_string()),
                    "modes": match agent {
                        Agent::Claude => modes_value(CLAUDE_MODES),
                        // Antigravity reports its modes once a session starts.
                        _ => json!([]),
                    },
                })
            })
            .collect(),
    )
}

fn modes_value(modes: &[(&str, &str)]) -> Value {
    Value::Array(modes.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect())
}

// --- Alerts --------------------------------------------------------------------

/// Something the person should hear about even with the chat out of sight.
pub struct ChatAlert {
    pub kind: Attention,
    pub title: String,
    pub body: String,
}

pub type AlertSink = Arc<dyn Fn(&ChatSession, ChatAlert) + Send + Sync>;

// --- Session state ---------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Starting,
    Idle,
    Running,
}

/// How to answer a question the agent is waiting on.
enum Pending {
    Claude { input: Value, suggestions: Value },
    Acp { rpc_id: Value },
    PiDialog { id: String, method: String },
}

#[derive(Default)]
struct Proto {
    next_id: u64,
    /// Claude: user messages sent and not yet answered with a `result`.
    inflight: u32,
    /// Claude: assistant messages whose text arrived as stream deltas.
    streamed: HashSet<String>,
    /// Claude: the message the current stream events belong to.
    current_msg: String,
    /// ACP: ids of our requests, by purpose.
    acp_init: u64,
    acp_new: u64,
    acp_prompt: Option<u64>,
    acp_session: Option<String>,
    /// Pi and ACP: turn counter, to keep message keys apart across turns.
    turn: u64,
    /// Pi: assistant message counter within a run.
    pi_msg: u64,
    /// Pi: the model call of this run ended in an error.
    pi_failed: bool,
    /// Claude was asked to stop: its next error result is that, not a failure.
    interrupted: bool,
    /// ACP: a `session/load` is replaying history.
    acp_loading: bool,
    /// ACP: replayed turns to drop (the chat already shows them).
    acp_skip_turns: u64,
    /// ACP: the replayed turn the current updates belong to.
    acp_replay_turn: u64,
    acp_replay_in_user: bool,
    /// ACP: this load brings back turns made in the terminal.
    acp_import: bool,
    /// Last assistant text, for the "finished" notification.
    last_text: String,
}

struct ChatState {
    events: VecDeque<Value>,
    /// `seq` of `events[0]`.
    first_seq: u64,
    next_seq: u64,
    /// Changes whenever the summary (status, title, mode…) may have changed.
    version: u64,
    status: Status,
    title: Option<String>,
    model: Option<String>,
    mode: Option<String>,
    modes: Value,
    agent_session: Option<String>,
    pending: HashMap<String, Pending>,
    /// Prompts waiting for the agent to be ready (ACP runs one turn at a time).
    queued: VecDeque<String>,
    exited: bool,
    exit_code: Option<i32>,
    terminated: bool,
    viewers: usize,
    last_activity: u64,
    /// `chat` (the protocol process runs), `terminal` (the agent's own UI runs
    /// in `pty_id`) or `switching`.
    view: &'static str,
    pty_id: Option<String>,
    /// Where the terminal's turns start in the agent's own transcript.
    import: Option<ImportPoint>,
    /// Events pushed now are turns made in the terminal.
    importing: bool,
    proto: Proto,
}

/// Where to pick up turns made in the terminal.
enum ImportPoint {
    /// Claude and Pi: lines appended to their session file after `offset`.
    File { path: Option<PathBuf>, offset: u64 },
    /// Antigravity: turns of the replayed history after the first `n`.
    Turns(u64),
}

pub struct StartOptions {
    pub id: String,
    pub seq: u64,
    pub agent: Agent,
    pub cwd: String,
    pub mode: Option<String>,
    pub resume: Option<String>,
    /// Replaces the agent's executable and protocol arguments (tests).
    pub command: Option<Vec<String>>,
    /// Where the agent keeps its session files (tests); defaults per agent.
    pub sessions_root: Option<PathBuf>,
}

/// The running protocol process. `gen` changes whenever it is replaced, so the
/// old one ending isn't mistaken for the chat ending.
struct Proc {
    gen: u64,
    stdin: Option<ChildStdin>,
    child: Option<Child>,
    pid: u32,
}

pub struct ChatSession {
    pub id: String,
    pub seq: u64,
    pub agent: Agent,
    pub cwd: String,
    created: u64,
    state: Mutex<ChatState>,
    changed: Condvar,
    proc: Mutex<Proc>,
    command: Option<Vec<String>>,
    sessions_root: Option<PathBuf>,
    stderr_tail: Mutex<VecDeque<String>>,
    bus: Arc<EventBus>,
    alerts: AlertSink,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl ChatSession {
    pub fn start(opts: StartOptions, bus: Arc<EventBus>, alerts: AlertSink) -> Result<Arc<Self>, String> {
        if !Path::new(&opts.cwd).is_dir() {
            return Err(format!("No such folder: {}", opts.cwd));
        }
        let mode = opts.mode.clone().or_else(|| (opts.agent == Agent::Claude).then(|| "default".to_string()));
        let session = Arc::new(ChatSession {
            id: opts.id,
            seq: opts.seq,
            agent: opts.agent,
            cwd: opts.cwd,
            created: now_ms(),
            state: Mutex::new(ChatState {
                events: VecDeque::new(),
                first_seq: 0,
                next_seq: 0,
                version: 0,
                status: Status::Starting,
                title: None,
                model: None,
                mode,
                modes: match opts.agent {
                    Agent::Claude => modes_value(CLAUDE_MODES),
                    _ => json!([]),
                },
                agent_session: opts.resume.clone(),
                pending: HashMap::new(),
                queued: VecDeque::new(),
                exited: false,
                exit_code: None,
                terminated: false,
                viewers: 0,
                last_activity: now_ms(),
                view: "chat",
                pty_id: None,
                import: None,
                importing: false,
                proto: Proto { next_id: 1, ..Default::default() },
            }),
            changed: Condvar::new(),
            proc: Mutex::new(Proc { gen: 0, stdin: None, child: None, pid: 0 }),
            command: opts.command.filter(|c| !c.is_empty()),
            sessions_root: opts.sessions_root,
            stderr_tail: Mutex::new(VecDeque::new()),
            bus,
            alerts,
        });
        session.spawn_process(opts.resume.as_deref())?;
        Ok(session)
    }

    fn lock_proc(&self) -> MutexGuard<'_, Proc> {
        self.proc.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts the protocol process, continuing `resume` if given.
    fn spawn_process(self: &Arc<Self>, resume: Option<&str>) -> Result<(), String> {
        // Claude takes the id we pick, so the terminal can continue it later.
        let (resume, new_session) = match (self.agent, resume) {
            (Agent::Claude, None) => (None, Some(new_uuid())),
            // Nothing was said in either place: there is nothing to resume yet.
            (Agent::Claude, Some(id)) if self.command.is_none() && self.session_file(id).is_none() => (None, Some(id.to_string())),
            (_, resume) => (resume, None),
        };
        let mode = self.lock().mode.clone();
        let argv = match &self.command {
            Some(argv) => argv.clone(),
            None => {
                let program = self.agent.locate().ok_or_else(|| {
                    format!("{} isn't installed (no `{}` found)", self.agent.label(), self.agent.program())
                })?;
                let mut argv = vec![program.to_string_lossy().to_string()];
                argv.extend(self.agent.protocol_args(mode.as_deref(), resume, new_session.as_deref()));
                argv
            }
        };

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A server started from inside a Claude Code session must not make
            // the agents it runs think they are nested in one.
            .env_remove("CLAUDECODE")
            .env("GHOST_MUX_CHAT_ID", &self.id);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Its own process group, so closing the chat stops the tools it runs too.
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| format!("Couldn't start {}: {e}", argv[0]))?;
        let stdout = child.stdout.take().ok_or("No stdout")?;
        let stderr = child.stderr.take();
        let pid = child.id();
        let gen = {
            let mut proc = self.lock_proc();
            proc.gen += 1;
            proc.pid = child.id();
            proc.stdin = child.stdin.take();
            proc.child = Some(child);
            proc.gen
        };
        if let Some(id) = new_session {
            self.lock().agent_session = Some(id);
        }
        self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).clear();

        if let Some(stderr) = stderr {
            let s = self.clone();
            thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let mut tail = s.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
                    tail.push_back(line);
                    while tail.len() > STDERR_LINES {
                        tail.pop_front();
                    }
                }
            });
        }

        let s = self.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) if s.lock_proc().gen == gen => s.handle_line(&line),
                    Ok(_) => {}
                }
            }
            s.reap(gen, pid);
        });

        self.begin(resume);
        Ok(())
    }

    /// Stops the protocol process on purpose (its exit is not the chat's end)
    /// and waits for it to be gone.
    fn stop_process(&self) {
        let pid = {
            let mut proc = self.lock_proc();
            proc.gen += 1;
            proc.stdin.take();
            proc.pid
        };
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut signalled = false;
        loop {
            if self.lock_proc().child.is_none() {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // Closing stdin is usually enough; give it a moment, then insist.
            if !signalled && now + Duration::from_secs(4) >= deadline {
                signalled = true;
                signal_group(pid, false);
            }
            thread::sleep(Duration::from_millis(50));
        }
        signal_group(pid, true);
        if let Some(mut child) = self.lock_proc().child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn lock(&self) -> MutexGuard<'_, ChatState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` on the state, then wakes viewers, sends what `f` queued for the
    /// agent, raises alerts, and tells the session list about summary changes.
    fn update<R>(&self, f: impl FnOnce(&mut ChatState, &mut Outbox) -> R) -> R {
        let mut outbox = Outbox::default();
        let (result, summary_changed) = {
            let mut st = self.lock();
            let before = summary_key(&st);
            let result = f(&mut st, &mut outbox);
            let changed = summary_key(&st) != before;
            if changed {
                st.version += 1;
            }
            (result, changed)
        };
        self.changed.notify_all();
        for message in &outbox.send {
            if let Err(e) = self.write(message) {
                eprintln!("chat {}: {e}", self.id);
            }
        }
        for alert in outbox.alerts {
            (self.alerts)(self, alert);
        }
        if summary_changed {
            self.bus.bump();
        }
        result
    }

    fn write(&self, message: &Value) -> Result<(), String> {
        let mut proc = self.lock_proc();
        let pipe = proc.stdin.as_mut().ok_or("The agent has stopped")?;
        let mut line = message.to_string();
        line.push('\n');
        pipe.write_all(line.as_bytes())
            .and_then(|_| pipe.flush())
            .map_err(|e| format!("Couldn't reach the agent: {e}"))
    }

    // --- Protocol start ---

    fn begin(&self, resume: Option<&str>) {
        let resume = resume.map(|s| s.to_string());
        self.update(|st, out| match self.agent {
            Agent::Claude => {
                out.send.push(json!({
                    "type": "control_request",
                    "request_id": "init",
                    "request": { "subtype": "initialize", "hooks": null },
                }));
                st.status = Status::Idle;
            }
            Agent::Antigravity => {
                let id = next_id(st);
                st.proto.acp_init = id;
                out.send.push(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 1,
                        "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                        "clientInfo": { "name": "ghost-mux", "version": env!("CARGO_PKG_VERSION") },
                    },
                }));
                // Kept for `session/new` or `session/load` once initialized.
                st.proto.acp_session = resume;
            }
            Agent::Pi => {
                out.send.push(json!({ "id": "state", "type": "get_state" }));
                st.status = Status::Idle;
            }
        });
    }

    // --- Requests from viewers ---

    pub fn send_prompt(&self, text: &str) -> Result<(), String> {
        let text = text.trim_end().to_string();
        if text.trim().is_empty() {
            return Err("Nothing to send".to_string());
        }
        self.update(|st, out| {
            if st.exited || st.terminated {
                return Err("The agent has stopped".to_string());
            }
            if st.view != "chat" {
                return Err("The conversation is in the terminal; switch back to the chat first".to_string());
            }
            push(st, json!({ "type": "user", "text": text }));
            if st.title.is_none() {
                // Until the agent names the conversation itself.
                let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                st.title = Some(truncate(first, 60).replace("\n… (truncated)", "…"));
            }
            match self.agent {
                Agent::Claude => {
                    out.send.push(json!({
                        "type": "user",
                        "message": { "role": "user", "content": text },
                        "parent_tool_use_id": null,
                        "session_id": st.agent_session.clone().unwrap_or_default(),
                    }));
                    st.proto.inflight += 1;
                    st.status = Status::Running;
                }
                Agent::Antigravity => {
                    if st.status == Status::Idle && st.proto.acp_prompt.is_none() {
                        acp_send_prompt(st, out, &text);
                    } else {
                        st.queued.push_back(text.clone());
                    }
                }
                Agent::Pi => {
                    let kind = if st.status == Status::Running { "follow_up" } else { "prompt" };
                    out.send.push(json!({ "type": kind, "message": text }));
                    st.status = Status::Running;
                }
            }
            Ok(())
        })
    }

    /// Answers a permission request or dialog with one of its options.
    pub fn answer(&self, request_id: &str, option: &str) -> Result<(), String> {
        self.update(|st, out| {
            let pending = st.pending.remove(request_id).ok_or("That question was already answered")?;
            let label = option_label(st, request_id, option);
            match pending {
                Pending::Claude { input, suggestions } => {
                    let response = match option {
                        "allow" => json!({ "behavior": "allow", "updatedInput": input }),
                        "always" => json!({ "behavior": "allow", "updatedInput": input, "updatedPermissions": suggestions }),
                        _ => json!({ "behavior": "deny", "message": "The user declined this action." }),
                    };
                    out.send.push(claude_control_response(request_id, response));
                }
                Pending::Acp { rpc_id } => {
                    out.send.push(json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "result": { "outcome": { "outcome": "selected", "optionId": option } },
                    }));
                }
                Pending::PiDialog { id, method } => {
                    let mut response = json!({ "type": "extension_ui_response", "id": id });
                    if option == "__cancel" {
                        response["cancelled"] = json!(true);
                    } else if method == "confirm" {
                        response["confirmed"] = json!(option == "yes");
                    } else {
                        response["value"] = json!(option);
                    }
                    out.send.push(response);
                }
            }
            push(st, json!({ "type": "permission_done", "id": request_id, "option": option, "choice": label }));
            Ok(())
        })
    }

    pub fn interrupt(&self) -> Result<(), String> {
        self.update(|st, out| {
            if st.exited {
                return Err("The agent has stopped".to_string());
            }
            cancel_pending(st, out);
            st.queued.clear();
            match self.agent {
                Agent::Claude => {
                    let id = next_id(st);
                    st.proto.interrupted = busy(st);
                    out.send.push(json!({
                        "type": "control_request",
                        "request_id": format!("interrupt-{id}"),
                        "request": { "subtype": "interrupt" },
                    }));
                }
                Agent::Antigravity => {
                    if let Some(session) = st.proto.acp_session.clone() {
                        out.send.push(json!({
                            "jsonrpc": "2.0",
                            "method": "session/cancel",
                            "params": { "sessionId": session },
                        }));
                    }
                }
                Agent::Pi => out.send.push(json!({ "type": "abort" })),
            }
            Ok(())
        })
    }

    pub fn set_mode(&self, mode: &str) -> Result<(), String> {
        self.update(|st, out| {
            let known = st.modes.as_array().map(|m| m.iter().any(|x| x["id"] == mode)).unwrap_or(false);
            if !known {
                return Err(format!("{} has no mode {mode:?}", self.agent.label()));
            }
            match self.agent {
                Agent::Claude => {
                    let id = next_id(st);
                    out.send.push(json!({
                        "type": "control_request",
                        "request_id": format!("mode-{id}"),
                        "request": { "subtype": "set_permission_mode", "mode": mode },
                    }));
                }
                Agent::Antigravity => {
                    let session = st.proto.acp_session.clone().ok_or("The agent isn't ready yet")?;
                    let id = next_id(st);
                    out.send.push(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "method": "session/set_mode",
                        "params": { "sessionId": session, "modeId": mode },
                    }));
                }
                Agent::Pi => return Err("Pi has no modes".to_string()),
            }
            st.mode = Some(mode.to_string());
            Ok(())
        })
    }

    /// Stops the agent and ends every viewer's connection. Returns the
    /// terminal it was handed to, if any, for the caller to close.
    pub fn terminate(self: &Arc<Self>) -> Option<String> {
        let pty = self.update(|st, out| {
            cancel_pending(st, out);
            st.terminated = true;
            st.pty_id.take()
        });
        // Closing stdin lets the agent exit cleanly; the signal makes sure it does.
        let pid = {
            let mut proc = self.lock_proc();
            proc.stdin.take();
            proc.child.as_ref().map(|_| proc.pid)
        };
        if let Some(pid) = pid {
            signal_group(pid, false);
            let me = self.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_secs(3));
                let proc = me.lock_proc();
                // Still not reaped, so the group id is still ours.
                if proc.child.is_some() {
                    signal_group(proc.pid, true);
                }
            });
        }
        pty
    }

    /// Waits for a protocol process once its output has ended; if it is still
    /// the current one, the chat has ended.
    fn reap(&self, gen: u64, pid: u32) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let code = loop {
            let mut proc = self.lock_proc();
            // A newer process may already be running: only touch our own.
            if proc.child.as_ref().map(|c| c.id()) != Some(pid) {
                break None;
            }
            match proc.child.as_mut().map(|c| c.try_wait()) {
                Some(Ok(Some(status))) => {
                    proc.child.take();
                    break status.code();
                }
                Some(Ok(None)) if Instant::now() < deadline => {}
                Some(Ok(None)) => {
                    if let Some(mut child) = proc.child.take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    break None;
                }
                _ => {
                    proc.child.take();
                    break None;
                }
            }
            drop(proc);
            thread::sleep(Duration::from_millis(50));
        };
        if self.lock_proc().gen != gen {
            // Replaced on purpose (handed to the terminal).
            return;
        }
        // Give the stderr reader a moment to catch the last lines.
        thread::sleep(Duration::from_millis(50));
        let tail: Vec<String> = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
        self.update(|st, _| {
            st.exited = true;
            st.exit_code = code;
            st.pending.clear();
            st.queued.clear();
            let mut event = json!({ "type": "exit", "code": code });
            if !st.terminated && code != Some(0) {
                let detail = tail.join("\n");
                if !detail.trim().is_empty() {
                    event["message"] = json!(truncate(&detail, 4000));
                }
            }
            push(st, event);
        });
        self.lock_proc().stdin.take();
    }

    // --- Handing the conversation to the terminal and back ---

    pub fn terminal_pty(&self) -> Option<String> {
        self.lock().pty_id.clone()
    }

    /// Stops the protocol process so the agent's own UI can continue the
    /// conversation, and returns the command line for that UI.
    pub fn hand_to_terminal(self: &Arc<Self>, force: bool) -> Result<Vec<String>, String> {
        {
            let st = self.lock();
            if st.terminated || st.exited {
                return Err("The agent has stopped".to_string());
            }
            if st.view != "chat" {
                return Err("This chat is already in the terminal".to_string());
            }
        }
        if self.is_busy() {
            if !force {
                return Err(format!("busy: {} is working; stop it first", self.agent.label()));
            }
            self.interrupt()?;
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut st = self.lock();
            while busy(&st) && Instant::now() < deadline {
                st = self.changed.wait_timeout(st, Duration::from_millis(200)).unwrap_or_else(|e| e.into_inner()).0;
            }
            if busy(&st) {
                return Err(format!("{} didn't stop in time", self.agent.label()));
            }
        }
        let (session, mode, turns) = {
            let st = self.lock();
            let session = st.agent_session.clone().ok_or_else(|| format!("{} isn't ready yet", self.agent.label()))?;
            let turns = st.events.iter().filter(|e| e["type"] == "user").count() as u64;
            (session, st.mode.clone(), turns)
        };
        let mut started = true;
        let import = match self.agent {
            Agent::Antigravity => ImportPoint::Turns(turns),
            _ => {
                let path = self.session_file(&session);
                let offset = path.as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()).unwrap_or(0);
                started = path.is_some() || self.command.is_some();
                ImportPoint::File { path, offset }
            }
        };
        self.update(|st, _| {
            st.view = "switching";
            st.import = Some(import);
        });
        self.stop_process();
        self.update(|st, _| {
            // Protocol state of the stopped process.
            let next_id = st.proto.next_id;
            let turn = st.proto.turn;
            st.proto = Proto { next_id, turn, ..Default::default() };
        });
        let mut argv = match &self.command {
            // Tests: the fake agent stands in for its own UI too.
            Some(argv) => argv.clone(),
            None => vec![self
                .agent
                .locate()
                .ok_or_else(|| format!("{} isn't installed", self.agent.label()))?
                .to_string_lossy()
                .to_string()],
        };
        argv.extend(self.agent.terminal_args(&session, mode.as_deref(), started));
        Ok(argv)
    }

    /// The agent's UI is running in `pty_id`.
    pub fn attach_terminal(&self, pty_id: &str) {
        self.update(|st, _| {
            st.view = "terminal";
            st.pty_id = Some(pty_id.to_string());
            st.status = Status::Idle;
            push(st, json!({ "type": "info", "marker": "terminal", "text": "Continued in the terminal" }));
        });
    }

    /// Brings the conversation back from the terminal (already closed by the
    /// caller): adds the turns made there, then restarts the protocol process.
    pub fn return_from_terminal(self: &Arc<Self>) -> Result<(), String> {
        let (session, import) = {
            let mut st = self.lock();
            if st.terminated {
                return Err("The chat was closed".to_string());
            }
            if st.view == "chat" {
                return Ok(());
            }
            st.view = "switching";
            (st.agent_session.clone(), st.import.take())
        };
        match import {
            Some(ImportPoint::File { path, offset }) => {
                let path = path.or_else(|| session.as_deref().and_then(|s| self.session_file(s)));
                if let Some(path) = path {
                    self.import_file(&path, offset);
                }
            }
            Some(ImportPoint::Turns(n)) => {
                let mut st = self.lock();
                st.proto.acp_skip_turns = n;
                st.proto.acp_replay_turn = 0;
                st.proto.acp_replay_in_user = false;
                st.proto.acp_import = true;
            }
            None => {}
        }
        self.update(|st, _| {
            st.pty_id = None;
            st.status = Status::Starting;
            st.view = "chat";
            push(st, json!({ "type": "info", "marker": "chat", "text": "Back in the chat" }));
        });
        self.spawn_process(session.as_deref()).map_err(|e| {
            self.update(|st, _| push(st, json!({ "type": "error", "message": e.clone() })));
            e
        })
    }

    /// Undoes `hand_to_terminal` when the terminal couldn't start.
    pub fn terminal_failed(self: &Arc<Self>, error: &str) {
        let session = self.update(|st, _| {
            st.import = None;
            st.view = "chat";
            push(st, json!({ "type": "error", "message": format!("Couldn't open the terminal: {error}") }));
            st.agent_session.clone()
        });
        let _ = self.spawn_process(session.as_deref());
    }

    fn is_busy(&self) -> bool {
        busy(&self.lock())
    }

    /// The agent's own record of the conversation.
    fn session_file(&self, session: &str) -> Option<PathBuf> {
        let home = || std::env::var_os("HOME").map(PathBuf::from);
        let (root, matches): (Option<PathBuf>, Box<dyn Fn(&str) -> bool>) = match self.agent {
            Agent::Claude => {
                let name = format!("{session}.jsonl");
                let root = self.sessions_root.clone().or_else(|| {
                    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| home().map(|h| h.join(".claude")))
                        .map(|d| d.join("projects"))
                });
                (root, Box::new(move |f: &str| f == name))
            }
            Agent::Pi => {
                let suffix = format!("_{session}.jsonl");
                let root = self.sessions_root.clone().or_else(|| home().map(|h| h.join(".pi/agent/sessions")));
                (root, Box::new(move |f: &str| f.ends_with(&suffix)))
            }
            Agent::Antigravity => return None,
        };
        let root = root?;
        // Sessions live one folder down, in a folder named after the project.
        std::fs::read_dir(&root).ok()?.flatten().filter(|d| d.path().is_dir()).find_map(|dir| {
            std::fs::read_dir(dir.path())
                .ok()?
                .flatten()
                .find(|f| matches(&f.file_name().to_string_lossy()))
                .map(|f| f.path())
        })
    }

    /// Adds the turns recorded in `path` after `offset` to the chat.
    fn import_file(&self, path: &Path, offset: u64) {
        let Ok(bytes) = std::fs::read(path) else { return };
        let start = (offset as usize).min(bytes.len());
        let text = String::from_utf8_lossy(&bytes[start..]).to_string();
        self.update(|st, out| {
            st.importing = true;
            for line in text.lines() {
                let Ok(entry) = serde_json::from_str::<Value>(line) else { continue };
                match self.agent {
                    Agent::Claude => import_claude_entry(st, out, &entry),
                    Agent::Pi => import_pi_entry(st, &entry),
                    Agent::Antigravity => {}
                }
            }
            st.importing = false;
            // Nothing the terminal did is waiting on this chat.
            out.alerts.clear();
            out.send.clear();
        });
    }

    // --- Agent output ---

    fn handle_line(&self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return;
        };
        self.update(|st, out| {
            st.last_activity = now_ms();
            match self.agent {
                Agent::Claude => claude_message(st, out, self.agent, &message),
                Agent::Antigravity => acp_message(st, out, self.agent, &self.cwd, &message),
                Agent::Pi => pi_message(st, out, self.agent, &message),
            }
        });
    }

    // --- Reading ---

    pub fn summary(&self) -> Value {
        let st = self.lock();
        self.summary_of(&st)
    }

    fn summary_of(&self, st: &ChatState) -> Value {
        json!({
            "chat_id": self.id,
            "agent": self.agent.id(),
            "agent_label": self.agent.label(),
            "cwd": self.cwd,
            "created": self.created,
            "status": status_name(st),
            "title": st.title,
            "model": st.model,
            "mode": st.mode,
            "modes": st.modes,
            "agent_session": st.agent_session,
            "waiting": st.pending.len(),
            "exited": st.exited,
            "exit_code": st.exit_code,
            "viewers": st.viewers,
            "last_activity": st.last_activity,
            "view": st.view,
            "pty_id": st.pty_id,
        })
    }


    /// Events from `since` on (`reset` if those are no longer kept).
    pub fn read(&self, since: Option<u64>) -> Value {
        let st = self.lock();
        let (from, reset) = resume_point(&st, since);
        let events: Vec<Value> = st.events.iter().skip((from - st.first_seq) as usize).cloned().collect();
        json!({ "reset": reset, "events": events, "next": st.next_seq, "state": self.summary_of(&st) })
    }
}

#[derive(Default)]
struct Outbox {
    send: Vec<Value>,
    alerts: Vec<ChatAlert>,
}

fn busy(st: &ChatState) -> bool {
    matches!(st.status, Status::Running) || !st.pending.is_empty() || !st.queued.is_empty()
}

fn signal_group(pid: u32, force: bool) {
    #[cfg(unix)]
    if pid > 0 {
        unsafe {
            libc::killpg(pid as libc::pid_t, if force { libc::SIGKILL } else { libc::SIGTERM });
        }
    }
    #[cfg(not(unix))]
    let _ = (pid, force);
}

/// A random version 4 UUID.
fn new_uuid() -> String {
    let mut b = crate::crypto::random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn status_name(st: &ChatState) -> &'static str {
    if st.exited {
        "exited"
    } else if st.view == "terminal" {
        "terminal"
    } else if st.view == "switching" {
        "switching"
    } else if !st.pending.is_empty() {
        "waiting"
    } else {
        match st.status {
            Status::Starting => "starting",
            Status::Idle => "idle",
            Status::Running => "running",
        }
    }
}

fn summary_key(st: &ChatState) -> (String, Option<String>, Option<String>, Option<String>, usize, bool, usize, Option<String>, Option<String>) {
    (
        status_name(st).to_string(),
        st.title.clone(),
        st.model.clone(),
        st.mode.clone(),
        st.pending.len(),
        st.exited,
        st.viewers,
        st.modes.as_array().map(|m| m.len().to_string()),
        st.pty_id.clone(),
    )
}

fn resume_point(st: &ChatState, since: Option<u64>) -> (u64, bool) {
    match since {
        Some(s) if s >= st.first_seq && s <= st.next_seq => (s, false),
        _ => (st.first_seq, true),
    }
}

fn next_id(st: &mut ChatState) -> u64 {
    let id = st.proto.next_id;
    st.proto.next_id += 1;
    id
}

fn push(st: &mut ChatState, mut event: Value) {
    if st.importing {
        event["via"] = json!("terminal");
    }
    event["seq"] = json!(st.next_seq);
    event["ts"] = json!(now_ms());
    st.next_seq += 1;
    st.events.push_back(event);
    while st.events.len() > MAX_EVENTS {
        st.events.pop_front();
        st.first_seq += 1;
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}\n… (truncated)")
}

/// Plain text out of the many shapes tool results come in.
fn text_of(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(text_of).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n"),
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(|t| t.as_str()) {
                return text.to_string();
            }
            for key in ["content", "output", "stdout", "result"] {
                if let Some(inner) = map.get(key) {
                    let text = text_of(inner);
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
            if map.get("type").and_then(|t| t.as_str()) == Some("image") {
                return "[image]".to_string();
            }
            value.to_string()
        }
        other => other.to_string(),
    }
}

/// A one-line description of a tool call from its input.
fn tool_title(name: &str, input: &Value) -> String {
    for key in [
        "command", "CommandLine", "cmd", "file_path", "filePath", "path", "Path", "AbsolutePath",
        "TargetFile", "pattern", "Query", "query", "url", "Url", "description", "prompt",
    ] {
        if let Some(s) = input.get(key).and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
            let first = s.lines().next().unwrap_or(s);
            return truncate(first, 200).replace("\n… (truncated)", "…");
        }
    }
    name.to_string()
}

fn option_label(st: &ChatState, request_id: &str, option: &str) -> String {
    st.events
        .iter()
        .rev()
        .find(|e| e["type"] == "permission" && e["id"] == request_id)
        .and_then(|e| e["options"].as_array().cloned())
        .and_then(|opts| opts.into_iter().find(|o| o["id"] == option))
        .and_then(|o| o["label"].as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| if option == "__cancel" { "Cancelled".to_string() } else { option.to_string() })
}

/// Declines every open question, as protocols require before a cancel.
fn cancel_pending(st: &mut ChatState, out: &mut Outbox) {
    let pending: Vec<(String, Pending)> = st.pending.drain().collect();
    for (id, pending) in pending {
        match pending {
            Pending::Claude { .. } => out.send.push(claude_control_response(
                &id,
                json!({ "behavior": "deny", "message": "The user stopped the turn.", "interrupt": true }),
            )),
            Pending::Acp { rpc_id } => out.send.push(json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "result": { "outcome": { "outcome": "cancelled" } },
            })),
            Pending::PiDialog { id: dialog, .. } => {
                out.send.push(json!({ "type": "extension_ui_response", "id": dialog, "cancelled": true }))
            }
        }
        push(st, json!({ "type": "permission_done", "id": id, "option": "__cancel", "choice": "Cancelled" }));
    }
}

fn finished_alert(agent: Agent, st: &ChatState) -> ChatAlert {
    let snippet = st.proto.last_text.split_whitespace().collect::<Vec<_>>().join(" ");
    ChatAlert {
        kind: Attention::Finished,
        title: format!("{} finished", agent.label()),
        body: if snippet.is_empty() { st.title.clone().unwrap_or_default() } else { truncate(&snippet, 140).replace("\n… (truncated)", "…") },
    }
}

fn permission_alert(agent: Agent, title: &str) -> ChatAlert {
    ChatAlert {
        kind: Attention::NeedsInput,
        title: format!("{} needs your approval", agent.label()),
        body: title.to_string(),
    }
}

fn push_text(st: &mut ChatState, kind: &str, msg: String, delta: &str) {
    if delta.is_empty() {
        return;
    }
    if kind == "text" {
        // Only the latest message counts for the notification.
        if st.events.back().map(|e| e["type"] != "text" || e["msg"] != msg.as_str()).unwrap_or(true) {
            st.proto.last_text.clear();
        }
        st.proto.last_text.push_str(delta);
        if st.proto.last_text.len() > 2000 {
            let cut = st.proto.last_text.len() - 1000;
            let cut = (cut..st.proto.last_text.len()).find(|i| st.proto.last_text.is_char_boundary(*i)).unwrap_or(0);
            st.proto.last_text.drain(..cut);
        }
    }
    push(st, json!({ "type": kind, "msg": msg, "delta": delta }));
}

// --- Claude Code (stream-json control protocol) ----------------------------------

fn claude_control_response(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id, "response": response },
    })
}

fn claude_message(st: &mut ChatState, out: &mut Outbox, agent: Agent, m: &Value) {
    let subagent = !m["parent_tool_use_id"].is_null();
    match m["type"].as_str().unwrap_or("") {
        "system" => match m["subtype"].as_str().unwrap_or("") {
            "init" => {
                st.agent_session = m["session_id"].as_str().map(|s| s.to_string());
                st.model = m["model"].as_str().map(|s| s.to_string());
                if let Some(mode) = m["permissionMode"].as_str() {
                    st.mode = Some(mode.to_string());
                }
            }
            "compact_boundary" => push(st, json!({ "type": "info", "text": "Conversation compacted" })),
            _ => {}
        },
        "control_response" => {
            let response = &m["response"];
            if response["subtype"] == "error" {
                let error = response["error"].as_str().unwrap_or("request failed");
                push(st, json!({ "type": "error", "message": format!("{}: {error}", agent.label()) }));
            }
        }
        "control_request" => {
            let request_id = m["request_id"].as_str().unwrap_or("").to_string();
            let request = &m["request"];
            if request["subtype"] == "can_use_tool" {
                let tool = request["tool_name"].as_str().unwrap_or("tool").to_string();
                let input = request["input"].clone();
                let suggestions = request["permission_suggestions"].clone();
                let title = tool_title(&tool, &input);
                let mut options = vec![json!({ "id": "allow", "label": "Allow", "kind": "allow_once" })];
                if suggestions.as_array().map(|s| !s.is_empty()).unwrap_or(false) {
                    let accepts_edits = suggestions
                        .as_array()
                        .map(|s| s.iter().any(|x| x["type"] == "setMode" && x["mode"] == "acceptEdits"))
                        .unwrap_or(false);
                    let label = if accepts_edits { "Allow all edits this session" } else { "Always allow" };
                    options.push(json!({ "id": "always", "label": label, "kind": "allow_always" }));
                }
                options.push(json!({ "id": "deny", "label": "Deny", "kind": "reject_once" }));
                push(st, json!({
                    "type": "permission",
                    "id": request_id,
                    "tool": tool,
                    "title": title,
                    "description": request["description"],
                    "input": input,
                    "tool_id": request["tool_use_id"],
                    "options": options,
                }));
                st.pending.insert(request_id, Pending::Claude { input, suggestions });
                out.alerts.push(permission_alert(agent, &title));
            } else {
                out.send.push(json!({
                    "type": "control_response",
                    "response": { "subtype": "error", "request_id": request_id, "error": "Not supported by ghost-mux" },
                }));
            }
        }
        "control_cancel_request" => {
            if let Some(id) = m["request_id"].as_str() {
                if st.pending.remove(id).is_some() {
                    push(st, json!({ "type": "permission_done", "id": id, "option": "__cancel", "choice": "Cancelled" }));
                }
            }
        }
        "stream_event" if !subagent => {
            let event = &m["event"];
            match event["type"].as_str().unwrap_or("") {
                "message_start" => {
                    st.proto.current_msg = event["message"]["id"].as_str().unwrap_or("").to_string();
                }
                "content_block_delta" => {
                    let msg = format!("{}:{}", st.proto.current_msg, event["index"]);
                    let delta = &event["delta"];
                    let current = st.proto.current_msg.clone();
                    match delta["type"].as_str().unwrap_or("") {
                        "text_delta" => {
                            st.proto.streamed.insert(current);
                            push_text(st, "text", msg, delta["text"].as_str().unwrap_or(""));
                        }
                        "thinking_delta" => {
                            st.proto.streamed.insert(current);
                            push_text(st, "thinking", msg, delta["thinking"].as_str().unwrap_or(""));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        "assistant" if !subagent => {
            let message = &m["message"];
            let msg_id = message["id"].as_str().unwrap_or("").to_string();
            let streamed = st.proto.streamed.contains(&msg_id);
            for (index, block) in message["content"].as_array().into_iter().flatten().enumerate() {
                match block["type"].as_str().unwrap_or("") {
                    "tool_use" => {
                        let name = block["name"].as_str().unwrap_or("tool");
                        push(st, json!({
                            "type": "tool",
                            "id": block["id"],
                            "name": name,
                            "title": tool_title(name, &block["input"]),
                            "input": block["input"],
                            "status": "running",
                        }));
                    }
                    "text" if !streamed => {
                        push_text(st, "text", format!("{msg_id}:{index}"), block["text"].as_str().unwrap_or(""))
                    }
                    "thinking" if !streamed => {
                        push_text(st, "thinking", format!("{msg_id}:{index}"), block["thinking"].as_str().unwrap_or(""))
                    }
                    _ => {}
                }
            }
            if let Some(error) = m["error"].as_str() {
                push(st, json!({ "type": "error", "message": error }));
            }
        }
        "user" if !subagent => {
            for block in m["message"]["content"].as_array().into_iter().flatten() {
                if block["type"] == "tool_result" {
                    let failed = block["is_error"].as_bool().unwrap_or(false);
                    push(st, json!({
                        "type": "tool",
                        "id": block["tool_use_id"],
                        "status": if failed { "error" } else { "done" },
                        "output": truncate(&text_of(&block["content"]), MAX_OUTPUT_CHARS),
                    }));
                }
            }
        }
        "result" => {
            st.proto.inflight = st.proto.inflight.saturating_sub(1);
            if st.proto.inflight == 0 {
                st.status = Status::Idle;
            }
            let stopped = std::mem::take(&mut st.proto.interrupted) && m["subtype"] != "success";
            let failed = m["is_error"].as_bool().unwrap_or(false) && !stopped;
            let stop = if stopped { Some("interrupted") } else { m["stop_reason"].as_str().or(m["subtype"].as_str()) };
            let mut event = json!({
                "type": "turn_end",
                "stop": stop,
                "cost_usd": m["total_cost_usd"],
                "duration_ms": m["duration_ms"],
            });
            if failed {
                let reason = m["result"].as_str().map(|s| s.to_string()).unwrap_or_else(|| {
                    m["subtype"].as_str().unwrap_or("error").replace('_', " ")
                });
                event["error"] = json!(reason);
            }
            push(st, event);
            if st.status == Status::Idle && !stopped {
                out.alerts.push(finished_alert(agent, st));
            }
        }
        _ => {}
    }
}

// --- Antigravity (Agent Client Protocol) -------------------------------------------

fn acp_send_prompt(st: &mut ChatState, out: &mut Outbox, text: &str) {
    let Some(session) = st.proto.acp_session.clone() else {
        st.queued.push_front(text.to_string());
        return;
    };
    let id = next_id(st);
    st.proto.acp_prompt = Some(id);
    st.proto.turn += 1;
    st.status = Status::Running;
    out.send.push(json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": { "sessionId": session, "prompt": [{ "type": "text", "text": text }] },
    }));
}

fn acp_status(status: &Value) -> Option<&'static str> {
    match status.as_str()? {
        "pending" => Some("pending"),
        "in_progress" => Some("running"),
        "completed" => Some("done"),
        "failed" => Some("error"),
        _ => None,
    }
}

fn acp_message(st: &mut ChatState, out: &mut Outbox, agent: Agent, cwd: &str, m: &Value) {
    let method = m["method"].as_str();
    let has_id = m.get("id").map(|id| !id.is_null()).unwrap_or(false);

    // A request from the agent.
    if let (Some(method), true) = (method, has_id) {
        if method == "session/request_permission" {
            let params = &m["params"];
            let call = &params["toolCall"];
            let input = if call["rawInput"].is_null() { call["args"].clone() } else { call["rawInput"].clone() };
            let tool = call["name"].as_str().or(call["kind"].as_str()).unwrap_or("tool").to_string();
            let title = call["title"].as_str().map(|s| s.to_string()).unwrap_or_else(|| tool_title(&tool, &input));
            let options: Vec<Value> = params["options"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|o| json!({ "id": o["optionId"], "label": o["name"], "kind": o["kind"] }))
                .collect();
            let request_id = match &m["id"] {
                Value::String(id) => format!("acp-{id}"),
                other => format!("acp-{other}"),
            };
            push(st, json!({
                "type": "permission",
                "id": request_id,
                "tool": tool,
                "title": title,
                "input": input,
                "tool_id": call["toolCallId"],
                "options": options,
            }));
            st.pending.insert(request_id, Pending::Acp { rpc_id: m["id"].clone() });
            out.alerts.push(permission_alert(agent, &title));
        } else {
            out.send.push(json!({
                "jsonrpc": "2.0",
                "id": m["id"],
                "error": { "code": -32601, "message": format!("{method} is not supported by ghost-mux") },
            }));
        }
        return;
    }

    // A notification.
    if let Some(method) = method {
        if method == "session/update" {
            let update = &m["params"]["update"];
            if st.proto.acp_loading {
                // History replayed by `session/load`: count its turns, and drop
                // the ones the chat already shows.
                let is_user = update["sessionUpdate"] == "user_message_chunk";
                if is_user && !st.proto.acp_replay_in_user {
                    st.proto.acp_replay_turn += 1;
                }
                st.proto.acp_replay_in_user = is_user;
                if st.proto.acp_replay_turn <= st.proto.acp_skip_turns {
                    return;
                }
                st.importing = st.proto.acp_import;
                acp_update(st, update);
                st.importing = false;
            } else {
                acp_update(st, update);
            }
        }
        return;
    }

    // A response to one of our requests.
    let Some(id) = m["id"].as_u64() else { return };
    let error = m["error"]["message"].as_str().map(|s| s.to_string());
    if id == st.proto.acp_init {
        if let Some(error) = error {
            push(st, json!({ "type": "error", "message": format!("{} didn't start: {error}", agent.label()) }));
            return;
        }
        let id = next_id(st);
        st.proto.acp_new = id;
        st.proto.acp_loading = st.proto.acp_session.is_some();
        let (method, params) = match st.proto.acp_session.clone() {
            Some(session) => ("session/load", json!({ "sessionId": session, "cwd": cwd, "mcpServers": [] })),
            None => ("session/new", json!({ "cwd": cwd, "mcpServers": [] })),
        };
        out.send.push(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    } else if id == st.proto.acp_new {
        st.proto.acp_loading = false;
        st.proto.acp_import = false;
        st.proto.acp_skip_turns = 0;
        if let Some(error) = error {
            let hint = if error.to_lowercase().contains("auth") {
                " (run `agy` in a terminal once to sign in)"
            } else {
                ""
            };
            push(st, json!({ "type": "error", "message": format!("{} couldn't open a session: {error}{hint}", agent.label()) }));
            st.queued.clear();
            st.status = Status::Idle;
            return;
        }
        let result = &m["result"];
        if let Some(session) = result["sessionId"].as_str() {
            st.proto.acp_session = Some(session.to_string());
        }
        st.agent_session = st.proto.acp_session.clone();
        if let Some(modes) = result["modes"]["availableModes"].as_array() {
            st.modes = Value::Array(
                modes.iter().map(|x| json!({ "id": x["id"], "name": x["name"], "description": x["description"] })).collect(),
            );
            st.mode = result["modes"]["currentModeId"].as_str().map(|s| s.to_string());
        }
        if let Some(model) = result["models"]["currentModelId"].as_str() {
            let name = result["models"]["availableModels"]
                .as_array()
                .and_then(|all| all.iter().find(|x| x["modelId"] == model))
                .and_then(|x| x["name"].as_str())
                .unwrap_or(model);
            st.model = Some(name.to_string());
        }
        st.status = Status::Idle;
        if let Some(next) = st.queued.pop_front() {
            acp_send_prompt(st, out, &next);
        }
    } else if Some(id) == st.proto.acp_prompt {
        st.proto.acp_prompt = None;
        st.status = Status::Idle;
        let mut event = json!({ "type": "turn_end", "stop": m["result"]["stopReason"] });
        if let Some(error) = error {
            event["error"] = json!(error);
        }
        push(st, event);
        let stopped = m["result"]["stopReason"] == "cancelled";
        if let Some(next) = st.queued.pop_front() {
            acp_send_prompt(st, out, &next);
        } else if !stopped {
            // A turn the user stopped needs no announcement.
            out.alerts.push(finished_alert(agent, st));
        }
    } else if let Some(error) = error {
        push(st, json!({ "type": "error", "message": error }));
    }
}

// --- Turns made in the terminal ---------------------------------------------------

/// One line of Claude's session transcript.
fn import_claude_entry(st: &mut ChatState, out: &mut Outbox, e: &Value) {
    if e["isSidechain"] == true || e["isMeta"] == true {
        return;
    }
    let content = &e["message"]["content"];
    match e["type"].as_str().unwrap_or("") {
        "user" => {
            let prompt = match content {
                Value::String(text) => text.clone(),
                Value::Array(blocks) => blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            // Slash commands, reminders and interrupt notes are not prompts.
            let prompt = prompt.trim();
            if !prompt.is_empty() && !prompt.starts_with('<') && !prompt.starts_with("[Request interrupted") {
                push(st, json!({ "type": "user", "text": prompt }));
            }
            if let Value::Array(blocks) = content {
                let results: Vec<Value> = blocks.iter().filter(|b| b["type"] == "tool_result").cloned().collect();
                if !results.is_empty() {
                    let message = json!({ "type": "user", "message": { "content": results }, "parent_tool_use_id": null });
                    claude_message(st, out, Agent::Claude, &message);
                }
            }
        }
        // Claude writes a placeholder reply ("No response requested.") after an interrupt.
        "assistant" if e["message"]["model"] == "<synthetic>" => {}
        "assistant" => {
            let message = json!({ "type": "assistant", "message": e["message"], "parent_tool_use_id": null });
            claude_message(st, out, Agent::Claude, &message);
        }
        _ => {}
    }
}

/// One line of a Pi session file.
fn import_pi_entry(st: &mut ChatState, e: &Value) {
    if e["type"] != "message" {
        return;
    }
    let m = &e["message"];
    let key = e["id"].as_str().unwrap_or("pi").to_string();
    match m["role"].as_str().unwrap_or("") {
        "user" => {
            let text = text_of(&m["content"]);
            if !text.trim().is_empty() {
                push(st, json!({ "type": "user", "text": text }));
            }
        }
        "assistant" => {
            for (i, block) in m["content"].as_array().into_iter().flatten().enumerate() {
                match block["type"].as_str().unwrap_or("") {
                    "text" => push_text(st, "text", format!("{key}:{i}"), block["text"].as_str().unwrap_or("")),
                    "thinking" => push_text(st, "thinking", format!("{key}:{i}"), block["thinking"].as_str().unwrap_or("")),
                    "toolCall" => {
                        let name = block["name"].as_str().unwrap_or("tool");
                        push(st, json!({
                            "type": "tool",
                            "id": block["id"],
                            "name": name,
                            "title": tool_title(name, &block["arguments"]),
                            "input": block["arguments"],
                            "status": "running",
                        }));
                    }
                    _ => {}
                }
            }
            if m["stopReason"] == "error" {
                let error = m["errorMessage"].as_str().unwrap_or("The model returned an error");
                push(st, json!({ "type": "error", "message": truncate(error, 2000) }));
            }
        }
        "toolResult" => {
            let failed = m["isError"].as_bool().unwrap_or(false);
            push(st, json!({
                "type": "tool",
                "id": m["toolCallId"],
                "status": if failed { "error" } else { "done" },
                "output": truncate(&text_of(&m["content"]), MAX_OUTPUT_CHARS),
            }));
        }
        _ => {}
    }
}

fn acp_update(st: &mut ChatState, u: &Value) {
    let turn = st.proto.turn;
    let key = |u: &Value| format!("{turn}:{}", u["messageId"].as_str().unwrap_or("m"));
    match u["sessionUpdate"].as_str().unwrap_or("") {
        "agent_message_chunk" => {
            let text = text_of(&u["content"]);
            push_text(st, "text", key(u), &text);
        }
        "agent_thought_chunk" => {
            let text = text_of(&u["content"]);
            push_text(st, "thinking", key(u), &text);
        }
        // Sent while `session/load` replays an earlier conversation.
        "user_message_chunk" => {
            let text = text_of(&u["content"]);
            if !text.is_empty() {
                push(st, json!({ "type": "user", "text": text }));
            }
        }
        "tool_call" | "tool_call_update" => {
            let mut event = json!({ "type": "tool", "id": u["toolCallId"] });
            if let Some(name) = u["name"].as_str().or(u["kind"].as_str()) {
                event["name"] = json!(name);
            }
            if let Some(title) = u["title"].as_str() {
                event["title"] = json!(title);
            }
            let input = if u["rawInput"].is_null() { &u["args"] } else { &u["rawInput"] };
            if !input.is_null() {
                event["input"] = input.clone();
            }
            if let Some(status) = acp_status(&u["status"]) {
                event["status"] = json!(status);
            }
            let output = if !u["content"].is_null() { text_of(&u["content"]) } else { text_of(&u["rawOutput"]) };
            if !output.is_empty() {
                event["output"] = json!(truncate(&output, MAX_OUTPUT_CHARS));
            }
            push(st, event);
        }
        "plan" => {
            let entries: Vec<Value> = u["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| json!({ "content": e["content"], "status": e["status"] }))
                .collect();
            push(st, json!({ "type": "plan", "entries": entries }));
        }
        "session_info_update" => {
            if let Some(title) = u["title"].as_str() {
                st.title = Some(title.to_string());
            }
        }
        "current_mode_update" => {
            if let Some(mode) = u["currentModeId"].as_str() {
                st.mode = Some(mode.to_string());
            }
        }
        _ => {}
    }
}

// --- Pi (RPC mode) -------------------------------------------------------------------

fn pi_message(st: &mut ChatState, out: &mut Outbox, agent: Agent, m: &Value) {
    match m["type"].as_str().unwrap_or("") {
        "response" => {
            if m["success"] == false {
                let error = m["error"].as_str().unwrap_or("command failed");
                push(st, json!({ "type": "error", "message": format!("{}: {error}", agent.label()) }));
                if m["command"] == "prompt" {
                    st.status = Status::Idle;
                }
            } else if m["command"] == "get_state" {
                let data = &m["data"];
                st.model = data["model"]["name"].as_str().or(data["model"]["id"].as_str()).map(|s| s.trim().to_string());
                if let Some(session) = data["sessionId"].as_str() {
                    st.agent_session = Some(session.to_string());
                }
                if let Some(name) = data["sessionName"].as_str() {
                    st.title = Some(name.to_string());
                }
            }
        }
        "agent_start" => {
            st.status = Status::Running;
            st.proto.turn += 1;
            st.proto.pi_failed = false;
        }
        "message_start" if m["message"]["role"] == "assistant" => st.proto.pi_msg += 1,
        "message_update" => {
            let event = &m["assistantMessageEvent"];
            let msg = format!("{}:{}:{}", st.proto.turn, st.proto.pi_msg, event["contentIndex"]);
            match event["type"].as_str().unwrap_or("") {
                "text_delta" => push_text(st, "text", msg, event["delta"].as_str().unwrap_or("")),
                "thinking_delta" => push_text(st, "thinking", msg, event["delta"].as_str().unwrap_or("")),
                _ => {}
            }
        }
        "message_end" if m["message"]["role"] == "assistant" => match m["message"]["stopReason"].as_str() {
            Some("error") => {
                let error = m["message"]["errorMessage"].as_str().unwrap_or("The model returned an error");
                push(st, json!({ "type": "error", "message": truncate(error, 2000) }));
                st.proto.pi_failed = true;
            }
            Some("aborted") => push(st, json!({ "type": "info", "text": "Stopped" })),
            _ => {}
        },
        "tool_execution_start" => {
            let name = m["toolName"].as_str().unwrap_or("tool");
            push(st, json!({
                "type": "tool",
                "id": m["toolCallId"],
                "name": name,
                "title": tool_title(name, &m["args"]),
                "input": m["args"],
                "status": "running",
            }));
        }
        "tool_execution_update" => {
            push(st, json!({
                "type": "tool",
                "id": m["toolCallId"],
                "output": truncate(&text_of(&m["partialResult"]["content"]), MAX_OUTPUT_CHARS),
            }));
        }
        "tool_execution_end" => {
            let failed = m["isError"].as_bool().unwrap_or(false);
            push(st, json!({
                "type": "tool",
                "id": m["toolCallId"],
                "status": if failed { "error" } else { "done" },
                "output": truncate(&text_of(&m["result"]["content"]), MAX_OUTPUT_CHARS),
            }));
        }
        "agent_settled" => {
            st.status = Status::Idle;
            let stop = if st.proto.pi_failed { "error" } else { "end_turn" };
            push(st, json!({ "type": "turn_end", "stop": stop }));
            out.alerts.push(finished_alert(agent, st));
        }
        "auto_retry_start" => push(st, json!({ "type": "info", "text": "Retrying after an error…" })),
        "compaction_start" => push(st, json!({ "type": "info", "text": "Compacting the conversation…" })),
        "extension_error" => {
            let error = m["error"].as_str().unwrap_or("extension error");
            push(st, json!({ "type": "error", "message": error }));
        }
        "extension_ui_request" => pi_dialog(st, out, agent, m),
        _ => {}
    }
}

fn pi_dialog(st: &mut ChatState, out: &mut Outbox, agent: Agent, m: &Value) {
    let id = m["id"].as_str().unwrap_or("").to_string();
    let method = m["method"].as_str().unwrap_or("");
    let title = m["title"].as_str().or(m["message"].as_str()).unwrap_or("Pi asks").to_string();
    let options: Vec<Value> = match method {
        "confirm" => vec![
            json!({ "id": "yes", "label": "Yes", "kind": "allow_once" }),
            json!({ "id": "no", "label": "No", "kind": "reject_once" }),
        ],
        "select" => m["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| o.as_str())
            .map(|o| json!({ "id": o, "label": o, "kind": "select" }))
            .chain(std::iter::once(json!({ "id": "__cancel", "label": "Cancel", "kind": "reject_once" })))
            .collect(),
        "notify" => {
            if let Some(text) = m["message"].as_str() {
                push(st, json!({ "type": "info", "text": text }));
            }
            return;
        }
        "setTitle" => {
            if let Some(title) = m["title"].as_str() {
                st.title = Some(title.to_string());
            }
            return;
        }
        "input" | "editor" => {
            // Free-text dialogs have no UI here yet.
            out.send.push(json!({ "type": "extension_ui_response", "id": id, "cancelled": true }));
            push(st, json!({ "type": "info", "text": format!("Skipped a text prompt from a Pi extension: {title}") }));
            return;
        }
        _ => return,
    };
    let request_id = format!("pi-{id}");
    push(st, json!({
        "type": "permission",
        "id": request_id,
        "tool": "dialog",
        "title": title,
        "description": m["message"],
        "input": null,
        "options": options,
    }));
    st.pending.insert(request_id, Pending::PiDialog { id, method: method.to_string() });
    out.alerts.push(ChatAlert { kind: Attention::NeedsInput, title: format!("{} asks", agent.label()), body: title });
}

// --- Viewers ---------------------------------------------------------------------------

/// Serves one viewer of a chat until either side goes away.
///
/// Protocol: the server sends `hello` (`reset` tells the viewer to drop what it
/// has), then `events` batches, `state` summaries and `hb` heartbeats. The
/// viewer sends `prompt`, `answer`, `interrupt` and `mode` messages; failures
/// come back as `error`. Reconnecting with `since=<next seq>` resumes without
/// gaps or repeats.
pub fn serve_chat(conn: Arc<WsConn>, mut reader: WsReader, session: Arc<ChatSession>, since: Option<u64>) {
    session.update(|st, _| st.viewers += 1);

    let input_session = session.clone();
    let input_conn = conn.clone();
    let input_thread = thread::spawn(move || {
        loop {
            match reader.next() {
                Ok(Incoming::Text(text)) => {
                    let Ok(msg) = serde_json::from_str::<Value>(&text) else { continue };
                    let result = match msg["type"].as_str().unwrap_or("") {
                        "prompt" => input_session.send_prompt(msg["text"].as_str().unwrap_or("")),
                        "answer" => input_session.answer(
                            msg["id"].as_str().unwrap_or(""),
                            msg["option"].as_str().unwrap_or(""),
                        ),
                        "interrupt" => input_session.interrupt(),
                        "mode" => input_session.set_mode(msg["mode"].as_str().unwrap_or("")),
                        _ => Ok(()),
                    };
                    if let Err(e) = result {
                        let _ = input_conn.send_text(&json!({ "type": "error", "message": e }).to_string());
                    }
                }
                Ok(Incoming::Binary(_)) => {}
                Ok(Incoming::Close) | Err(_) => break,
            }
        }
        input_conn.shutdown();
        input_session.changed.notify_all();
    });

    match stream_chat(&conn, &session, since) {
        Ok(true) => conn.close(CLOSE_TERMINATED, "chat closed"),
        _ => conn.shutdown(),
    }
    let _ = input_thread.join();
    session.update(|st, _| st.viewers = st.viewers.saturating_sub(1));
}

/// Returns `Ok(true)` when the chat was closed for everyone.
fn stream_chat(conn: &WsConn, session: &ChatSession, since: Option<u64>) -> std::io::Result<bool> {
    let (mut cursor, mut seen_version) = {
        let st = session.lock();
        let (from, reset) = resume_point(&st, since);
        let hello = json!({
            "type": "hello",
            "chat_id": session.id,
            "reset": reset,
            "from": from,
            "state": session.summary_of(&st),
        });
        conn.send_text(&hello.to_string())?;
        (from, st.version)
    };

    loop {
        let mut texts = Vec::new();
        let mut closed = false;
        {
            let mut st = session.lock();
            let deadline = Instant::now() + HEARTBEAT;
            loop {
                if conn.is_closed() {
                    return Ok(false);
                }
                if st.terminated {
                    closed = true;
                    break;
                }
                if cursor < st.first_seq {
                    cursor = st.first_seq;
                    texts.push(json!({ "type": "hello", "chat_id": session.id, "reset": true, "from": cursor, "state": session.summary_of(&st) }).to_string());
                }
                if cursor < st.next_seq {
                    let start = (cursor - st.first_seq) as usize;
                    let batch: Vec<Value> = st.events.iter().skip(start).take(MAX_BATCH).cloned().collect();
                    cursor += batch.len() as u64;
                    texts.push(json!({ "type": "events", "events": batch, "next": cursor }).to_string());
                }
                if st.version != seen_version {
                    seen_version = st.version;
                    texts.push(json!({ "type": "state", "state": session.summary_of(&st) }).to_string());
                }
                if !texts.is_empty() {
                    break;
                }
                let now = Instant::now();
                if now >= deadline {
                    texts.push(r#"{"type":"hb"}"#.to_string());
                    break;
                }
                st = session.changed.wait_timeout(st, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
        }
        for text in &texts {
            conn.send_text(text)?;
        }
        if closed {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_titles_come_from_the_most_telling_input() {
        assert_eq!(tool_title("Bash", &json!({ "command": "ls -la\necho hi", "description": "List" })), "ls -la");
        assert_eq!(tool_title("Write", &json!({ "file_path": "/tmp/x.txt", "content": "hi" })), "/tmp/x.txt");
        assert_eq!(tool_title("run_command", &json!({ "CommandLine": "echo ok" })), "echo ok");
        assert_eq!(tool_title("Mystery", &json!({ "n": 1 })), "Mystery");
    }

    #[test]
    fn tool_output_is_flattened_to_text() {
        assert_eq!(text_of(&json!("plain")), "plain");
        assert_eq!(text_of(&json!([{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }])), "a\nb");
        assert_eq!(
            text_of(&json!([{ "type": "content", "content": { "type": "text", "text": "acp" } }])),
            "acp"
        );
        assert_eq!(text_of(&json!({ "output": "out", "exit_code": 0 })), "out");
    }

    #[test]
    fn agent_names_parse() {
        assert_eq!(Agent::parse("Claude-Code"), Some(Agent::Claude));
        assert_eq!(Agent::parse("antigravity"), Some(Agent::Antigravity));
        assert_eq!(Agent::parse("pi"), Some(Agent::Pi));
        assert_eq!(Agent::parse("vim"), None);
    }
}

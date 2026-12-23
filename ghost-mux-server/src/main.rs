use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};


use serde_json::Value;

// PTY dependencies
use portable_pty::CommandBuilder;

#[path = "../../src/agent_hooks.rs"]
mod agent_hooks;
mod auth;
mod chat;
mod crypto;
mod push;
#[path = "../../src/shell_process.rs"]
mod shell_process;
mod sessions;
mod ws;

use auth::{Auth, AuthOptions, RequestInfo};
use chat::{Agent, ChatSession};
use sessions::{Attention, EventBus, PtySession, SpawnOptions, CLOSE_UNAUTHORIZED, HEARTBEAT};


// --- Constants ---
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;


/// Normalizes agent hook event names (as in the desktop app's hook_server.rs).
/// Tool-use events mean the agent is working again (e.g. after an approval).
fn normalize_event(raw: &str) -> Option<&'static str> {
    match raw.to_lowercase().as_str() {
        // The agent opened: present, but not working on anything yet.
        "sessionstart" | "session_start" => Some("Ready"),
        "start" | "started" | "task_started" | "userpromptsubmit"
        | "pretooluse" | "posttooluse" | "posttoolusefailure" => Some("Start"),
        "stop" | "completed" | "sessionend" | "session_end" | "agent-turn-complete" | "task_complete" => Some("Stop"),
        "permissionrequest" | "waiting-for-input" | "exec_approval_request" | "apply_patch_approval_request" | "request_user_input" => Some("PermissionRequest"),
        _ => None,
    }
}

// --- Struct definitions ---

// Represents a language server workspace session
struct LspSession {
    _child: std::process::Child,
    writer: Arc<Mutex<std::process::ChildStdin>>,
    next_id: Arc<Mutex<i64>>,
    pending: Arc<Mutex<HashMap<i64, std::sync::mpsc::Sender<Result<Value, String>>>>>,
    diagnostics: Arc<Mutex<HashMap<String, Value>>>,
}

impl LspSession {
    pub fn start(cmd: &[String], workspace_root: &Path) -> Result<Self, String> {
        if cmd.is_empty() {
            return Err("Empty command".into());
        }
        let mut child = std::process::Command::new(&cmd[0])
            .args(&cmd[1..])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .current_dir(workspace_root)
            .spawn()
            .map_err(|e| e.to_string())?;

        let stdin = child.stdin.take().ok_or("Failed to get stdin")?;
        let stdout = child.stdout.take().ok_or("Failed to get stdout")?;
        let stderr = child.stderr.take().ok_or("Failed to get stderr")?;

        let writer = Arc::new(Mutex::new(stdin));
        let next_id = Arc::new(Mutex::new(0));
        let pending: Arc<Mutex<HashMap<i64, std::sync::mpsc::Sender<Result<Value, String>>>>> = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));

        // Stdout reader thread
        let pending_clone = pending.clone();
        let diagnostics_clone = diagnostics.clone();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.is_empty() {
                    break;
                }
                if !line.starts_with("Content-Length:") {
                    continue;
                }
                let len_str = line.trim_start_matches("Content-Length:").trim();
                let Ok(len) = len_str.parse::<usize>() else {
                    continue;
                };

                // Read empty line
                line.clear();
                if reader.read_line(&mut line).is_err() {
                    break;
                }

                // Read body
                let mut body = vec![0u8; len];
                if reader.read_exact(&mut body).is_err() {
                    break;
                }

                if let Ok(json) = serde_json::from_slice::<Value>(&body) {
                    if let Some(id) = json.get("id").and_then(|v| v.as_i64()) {
                        let mut p = pending_clone.lock().unwrap();
                        if let Some(tx) = p.remove(&id) {
                            if let Some(error) = json.get("error") {
                                let _ = tx.send(Err(error.to_string()));
                            } else if let Some(result) = json.get("result") {
                                let _ = tx.send(Ok(result.clone()));
                            } else {
                                let _ = tx.send(Ok(Value::Null));
                            }
                        }
                    } else if let Some(method) = json.get("method").and_then(|v| v.as_str()) {
                        if method == "textDocument/publishDiagnostics" {
                            if let Some(params) = json.get("params") {
                                if let (Some(uri), Some(diags)) = (params.get("uri"), params.get("diagnostics")) {
                                    let mut d = diagnostics_clone.lock().unwrap();
                                    d.insert(uri.as_str().unwrap_or("").to_string(), diags.clone());
                                }
                            }
                        }
                    }
                }
            }
        });

        // Stderr reader thread (just consume to prevent blocking)
        thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok() && !line.is_empty() {
                line.clear();
            }
        });

        Ok(Self {
            _child: child,
            writer,
            next_id,
            pending,
            diagnostics,
        })
    }

    pub fn send_request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = {
            let mut nid = self.next_id.lock().unwrap();
            *nid += 1;
            *nid
        };

        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let payload = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        let content = format!("Content-Length: {}\r\n\r\n{}", payload.len(), payload);

        let (tx, rx) = std::sync::mpsc::channel();
        {
            let mut p = self.pending.lock().unwrap();
            p.insert(id, tx);
        }

        {
            let mut w = self.writer.lock().unwrap();
            w.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
            w.flush().map_err(|e| e.to_string())?;
        }

        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|e| format!("LSP request timeout/error: {}", e))?
    }

    pub fn send_notification(&self, method: &str, params: Value) -> Result<(), String> {
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });

        let payload = serde_json::to_string(&req).map_err(|e| e.to_string())?;
        let content = format!("Content-Length: {}\r\n\r\n{}", payload.len(), payload);

        let mut w = self.writer.lock().unwrap();
        w.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
        w.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_diagnostics(&self) -> HashMap<String, Value> {
        self.diagnostics.lock().unwrap().clone()
    }
}

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Workspace {
    name: String,
    path: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct WorkspacesConfig {
    workspaces: Vec<Workspace>,
    active_path: String,
}

impl WorkspacesConfig {
    fn load() -> Self {
        let path = Path::new("workspaces.yaml");
        if path.exists() {
            if let Ok(content) = fs::read_to_string(path) {
                if let Ok(config) = serde_yaml::from_str::<WorkspacesConfig>(&content) {
                    return config;
                }
            }
        }
        // Fallback to default
        let current_dir = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .to_string_lossy()
            .to_string();
        let default_workspace = Workspace {
            name: Path::new(&current_dir)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "Workspace Root".to_string()),
            path: current_dir.clone(),
        };
        let config = WorkspacesConfig {
            workspaces: vec![default_workspace],
            active_path: current_dir,
        };
        let _ = config.save();
        config
    }

    fn save(&self) -> Result<(), String> {
        let path = Path::new("workspaces.yaml");
        let content = serde_yaml::to_string(self).map_err(|e| e.to_string())?;
        fs::write(path, content).map_err(|e| e.to_string())?;
        Ok(())
    }
}

// Global server context holding active states
struct ServerState {
    ptys: Mutex<HashMap<String, Arc<PtySession>>>,
    /// Agent chats, keyed like PTYs but with a `c` before the number.
    chats: Mutex<HashMap<String, Arc<ChatSession>>>,
    /// Test hook: replaces an agent's command line (`<agent>` for the chat
    /// protocol, `<agent>:terminal` for its own UI).
    agent_commands: Mutex<HashMap<String, Vec<String>>>,
    /// Test hook: where agents keep their session files.
    chat_sessions_root: Mutex<Option<PathBuf>>,
    lsps: Mutex<HashMap<String, LspSession>>,
    next_pty_id: AtomicU64,
    next_lsp_id: std::sync::atomic::AtomicUsize,
    /// WebSocket viewer ids; 0 is reserved for the `pty.resize` RPC.
    next_viewer_id: AtomicU64,
    port: u16,
    /// Address programs in a terminal use to reach the hook endpoint.
    hook_host: String,
    workspaces: Mutex<WorkspacesConfig>,
    /// Random per run and part of every PTY id, so a tab saved before a restart
    /// can't attach to an unrelated new session that reused its number.
    instance: String,
    bus: Arc<EventBus>,
    auth: Arc<Auth>,
    notifier: Arc<Notifier>,
}

/// Delivers agent alerts to open web tabs (over `/events`) and to subscribed
/// devices (over Web Push).
struct Notifier {
    bus: Arc<EventBus>,
    auth: Arc<Auth>,
    /// Contact sent to push services in the VAPID token.
    vapid_subject: String,
}

impl Notifier {
    /// `target` is `("pty_id", id)` or `("chat_id", id)`; the web app opens it.
    fn deliver(&self, target: (&str, &str), kind: Attention, title: String, body: String) {
        let (key, id) = target;
        let query = if key == "chat_id" { "chat" } else { "pty" };
        let mut note = serde_json::json!({
            "type": "notify",
            "kind": kind.as_str(),
            "title": title,
            "body": body,
            "ts": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0),
        });
        note[key] = Value::String(id.to_string());
        let note = self.bus.push_note(note);

        let subs = self.auth.push_subscriptions();
        if subs.is_empty() {
            return;
        }
        let Some(vapid) = self.auth.vapid(self.vapid_subject.clone()) else { return };
        let mut payload = serde_json::json!({
            "title": note["title"],
            "body": note["body"],
            "kind": note["kind"],
            "tag": format!("ghost-mux-{id}"),
            "url": format!("/?{query}={id}"),
            "ts": note["ts"],
        });
        payload[key] = Value::String(id.to_string());
        let payload = payload.to_string();
        let auth = self.auth.clone();
        thread::spawn(move || {
            for sub in subs {
                match push::send(&vapid, &sub, payload.as_bytes(), "high") {
                    Ok(()) => {}
                    Err(push::SendError::Gone) => {
                        auth.remove_subscription(&sub.endpoint);
                    }
                    Err(push::SendError::Other(e)) => eprintln!("push to {}: {}", sub.label, e),
                }
            }
        });
    }
}

/// Five base-36 characters that differ between server runs.
fn instance_tag() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos ^ ((std::process::id() as u64) << 20);
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    (0..5)
        .map(|_| {
            let c = ALPHABET[(x % 36) as usize] as char;
            x /= 36;
            c
        })
        .collect()
}

impl ServerState {
    fn new(port: u16, hook_host: String, auth: Arc<Auth>, vapid_subject: String) -> Self {
        let bus = Arc::new(EventBus::new());
        let notifier = Arc::new(Notifier { bus: bus.clone(), auth: auth.clone(), vapid_subject });
        Self {
            ptys: Mutex::new(HashMap::new()),
            chats: Mutex::new(HashMap::new()),
            agent_commands: Mutex::new(HashMap::new()),
            chat_sessions_root: Mutex::new(None),
            lsps: Mutex::new(HashMap::new()),
            next_pty_id: AtomicU64::new(1),
            next_lsp_id: std::sync::atomic::AtomicUsize::new(1),
            next_viewer_id: AtomicU64::new(1),
            port,
            hook_host,
            workspaces: Mutex::new(WorkspacesConfig::load()),
            instance: instance_tag(),
            bus,
            auth,
            notifier,
        }
    }

    /// Tells every open web tab (over `/events`) and every subscribed device
    /// (over Web Push) that an agent needs the user's attention.
    fn notify(&self, session: &PtySession, kind: Attention) {
        let agent = session
            .foreground_program()
            .map(|name| {
                let mut chars = name.chars();
                chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
            })
            .unwrap_or_else(|| "Agent".to_string());
        let title = match kind {
            Attention::Finished => format!("{agent} finished"),
            Attention::NeedsInput => format!("{agent} needs your input"),
        };
        let folder = Path::new(&session.cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| session.cwd.clone());
        // A chat continued in this terminal: the alert belongs to the chat.
        if let Some(chat) = self.chat_for_pty(&session.id) {
            let label = chat.agent.label();
            let title = match kind {
                Attention::Finished => format!("{label} finished"),
                Attention::NeedsInput => format!("{label} needs your input"),
            };
            let body = format!("In the terminal · {folder}");
            self.notifier.deliver(("chat_id", &chat.id), kind, title, body);
            return;
        }
        let short_id = session.id.rsplit('-').next().unwrap_or(&session.id).to_string();
        let body = format!("Terminal {short_id} · {folder}");
        self.notifier.deliver(("pty_id", &session.id), kind, title, body);
    }

    fn session(&self, pty_id: &str) -> Option<Arc<PtySession>> {
        self.ptys.lock().unwrap().get(pty_id).cloned()
    }

    /// Every session, oldest first.
    fn session_list(&self) -> Vec<Value> {
        let mut sessions: Vec<Arc<PtySession>> = self.ptys.lock().unwrap().values().cloned().collect();
        sessions.sort_by_key(|s| s.seq());
        sessions.iter().map(|s| s.info()).collect()
    }

    fn spawn_pty(&self, command_args: Option<Vec<String>>, cwd_str: Option<&str>, cols: usize, rows: usize) -> Result<String, String> {
        let seq = self.next_pty_id.fetch_add(1, Ordering::SeqCst);
        let id = format!("{}-{}", self.instance, seq);
        let hook_token = crypto::random_token::<16>();
        // notify.sh posts to "$GHOST_MUX_HOOK_URL/<event>".
        let hook_url = format!("http://{}:{}/hook/{}/{}", self.hook_host, self.port, id, hook_token);

        let mut cmd = match command_args {
            Some(ref args) if !args.is_empty() => {
                let mut cb = CommandBuilder::new(&args[0]);
                cb.args(&args[1..]);
                cb
            }
            _ => CommandBuilder::new_default_prog(),
        };

        if let Some(dir) = cwd_str {
            let path = Path::new(dir);
            if path.exists() {
                cmd.cwd(path);
            }
        }

        // Setup Environment variables for Agent hook detection
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("COLUMNS", cols.to_string());
        cmd.env("LINES", rows.to_string());
        cmd.env("GHOST_MUX_HOOK_URL", &hook_url);
        cmd.env("GHOST_MUX_TERMINAL_ID", &id);
        cmd.env("SUPERSET_HOST_AGENT_HOOK_URL", &hook_url);
        cmd.env("SUPERSET_TERMINAL_ID", &id);
        cmd.env("SUPERSET_WORKSPACE_ID", "1");
        cmd.env("SUPERSET_TAB_ID", &id);
        cmd.env("SUPERSET_PANE_ID", &id);
        cmd.env_remove("CLAUDECODE");
        if let Ok(home) = std::env::var("HOME") {
            cmd.env("SUPERSET_HOME_DIR", &format!("{}/.ghost-mux", home));
        } else if let Ok(home) = std::env::var("USERPROFILE") {
            cmd.env("SUPERSET_HOME_DIR", &format!("{}/.ghost-mux", home));
        }

        let session = PtySession::spawn(
            SpawnOptions {
                id: id.clone(),
                seq,
                cmd,
                cols: cols.min(u16::MAX as usize) as u16,
                rows: rows.min(u16::MAX as usize) as u16,
                cwd: cwd_str.unwrap_or(".").to_string(),
                hook_token,
            },
            self.bus.clone(),
        )?;
        self.ptys.lock().unwrap().insert(id.clone(), session);
        self.bus.bump();
        Ok(id)
    }

    /// Ends a terminal: politely first (`polite` keys, then a wait), then by hanging up.
    fn close_pty(&self, pty_id: &str, polite: &[&[u8]]) {
        let Some(pty) = self.session(pty_id) else { return };
        if !pty.is_exited() {
            for keys in polite {
                let _ = pty.write_input(keys.to_vec());
                if pty.wait_exited(Duration::from_millis(400)) {
                    break;
                }
            }
            pty.wait_exited(Duration::from_millis(1500));
        }
        self.ptys.lock().unwrap().remove(pty_id);
        pty.terminate();
        pty.wait_exited(Duration::from_secs(3));
        self.bus.bump();
    }

    /// The chat whose conversation runs in terminal `pty_id`, if any.
    fn chat_for_pty(&self, pty_id: &str) -> Option<Arc<ChatSession>> {
        self.chats.lock().unwrap().values().find(|c| c.terminal_pty().as_deref() == Some(pty_id)).cloned()
    }

    /// `chat.switch`: hands the conversation to the agent's own UI in a
    /// terminal, or back to the chat.
    fn switch_chat(&self, params: &Value) -> Result<Value, String> {
        let chat = self.chat(chat_id(params)?)?;
        let force = params.get("force").and_then(|f| f.as_bool()).unwrap_or(false);
        match params.get("to").and_then(|t| t.as_str()).ok_or("Missing to")? {
            "terminal" => {
                let mut argv = chat.hand_to_terminal(force)?;
                if let Some(fake) = self.agent_commands.lock().unwrap().get(&*format!("{}:terminal", chat.agent.id())) {
                    let rest: Vec<String> = argv.drain(1..).collect();
                    argv = fake.clone();
                    argv.extend(rest);
                }
                let cols = params.get("cols").and_then(|c| c.as_u64()).map(|c| c as usize).unwrap_or(DEFAULT_COLS);
                let rows = params.get("rows").and_then(|r| r.as_u64()).map(|r| r as usize).unwrap_or(DEFAULT_ROWS);
                match self.spawn_pty(Some(argv), Some(&chat.cwd), cols, rows) {
                    Ok(pty_id) => {
                        chat.attach_terminal(&pty_id);
                        Ok(serde_json::json!({ "view": "terminal", "pty_id": pty_id }))
                    }
                    Err(e) => {
                        chat.terminal_failed(&e);
                        Err(e)
                    }
                }
            }
            "chat" => {
                if let Some(pty_id) = chat.terminal_pty() {
                    if let Some(pty) = self.session(&pty_id) {
                        if pty.agent_busy() && !pty.is_exited() && !force {
                            return Err(format!("busy: {} is working in the terminal", chat.agent.label()));
                        }
                    }
                    // Ctrl-C twice leaves Claude, Antigravity and Pi alike.
                    self.close_pty(&pty_id, &[b"\x03", b"\x03", b"\x04"]);
                }
                chat.return_from_terminal()?;
                Ok(serde_json::json!({ "view": "chat" }))
            }
            other => Err(format!("Can't switch to {other:?}: use terminal or chat")),
        }
    }

    fn chat(&self, chat_id: &str) -> Result<Arc<ChatSession>, String> {
        self.chats.lock().unwrap().get(chat_id).cloned().ok_or_else(|| "Chat not found".to_string())
    }

    /// Every chat, oldest first.
    fn chat_list(&self) -> Vec<Value> {
        let mut chats: Vec<Arc<ChatSession>> = self.chats.lock().unwrap().values().cloned().collect();
        chats.sort_by_key(|c| c.seq);
        chats.iter().map(|c| c.summary()).collect()
    }

    fn start_chat(&self, params: &Value) -> Result<Value, String> {
        let name = params.get("agent").and_then(|a| a.as_str()).ok_or("Missing agent")?;
        let agent = Agent::parse(name).ok_or_else(|| format!("Unknown agent {name:?}: use claude, agy or pi"))?;
        let cwd = match params.get("cwd").and_then(|c| c.as_str()).filter(|c| !c.trim().is_empty()) {
            Some(cwd) => expand_user_path(cwd)?,
            None => {
                let active = self.workspaces.lock().unwrap().active_path.clone();
                if active.is_empty() { home_dir().ok_or("Missing cwd")? } else { PathBuf::from(active) }
            }
        };
        let text = |key: &str| params.get(key).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(|v| v.to_string());
        let seq = self.next_pty_id.fetch_add(1, Ordering::SeqCst);
        let id = format!("{}-c{}", self.instance, seq);
        let notifier = self.notifier.clone();
        let alerts: chat::AlertSink = Arc::new(move |session: &ChatSession, alert: chat::ChatAlert| {
            notifier.deliver(("chat_id", &session.id), alert.kind, alert.title, alert.body);
        });
        let session = ChatSession::start(
            chat::StartOptions {
                id: id.clone(),
                seq,
                agent,
                cwd: cwd.to_string_lossy().to_string(),
                mode: text("mode"),
                resume: text("resume"),
                command: self.agent_commands.lock().unwrap().get(agent.id()).cloned(),
                sessions_root: self.chat_sessions_root.lock().unwrap().clone(),
            },
            self.bus.clone(),
            alerts,
        )?;
        let summary = session.summary();
        self.chats.lock().unwrap().insert(id.clone(), session);
        self.bus.bump();
        Ok(serde_json::json!({ "chat_id": id, "chat": summary }))
    }

    fn execute_method(&self, method: &str, params: Value) -> Result<Value, String> {
        match method {
            // --- Workspace Methods ---
            "workspaces.list" => {
                let config = self.workspaces.lock().unwrap();
                Ok(serde_json::to_value(&*config).map_err(|e| e.to_string())?)
            }
            "workspaces.add" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                let create = params.get("create").and_then(|c| c.as_bool()).unwrap_or(false);
                let requested = expand_user_path(path_str)?;
                if create {
                    fs::create_dir_all(&requested)
                        .map_err(|e| format!("Couldn't create {}: {e}", requested.display()))?;
                }
                if !requested.exists() {
                    return Err(format!("No such folder: {}", requested.display()));
                }
                if !requested.is_dir() {
                    return Err(format!("Not a folder: {}", requested.display()));
                }
                let canonical_path = requested.canonicalize().map_err(|e| e.to_string())?;
                let path_string = canonical_path.to_string_lossy().to_string();
                let name = canonical_path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "Root Workspace".to_string());
                
                let mut config = self.workspaces.lock().unwrap();
                if !config.workspaces.iter().any(|w| w.path == path_string) {
                    config.workspaces.push(Workspace {
                        name: name.clone(),
                        path: path_string.clone(),
                    });
                }
                config.active_path = path_string.clone();
                config.save()?;
                
                Ok(serde_json::json!({
                    "success": true,
                    "workspace": {
                        "name": name,
                        "path": path_string
                    }
                }))
            }
            "workspaces.remove" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                let mut config = self.workspaces.lock().unwrap();
                config.workspaces.retain(|w| w.path != path_str);
                if config.active_path == path_str {
                    if let Some(first) = config.workspaces.first() {
                        config.active_path = first.path.clone();
                    } else {
                        // Reset to default CWD workspace
                        let current_dir = std::env::current_dir()
                            .unwrap_or_else(|_| PathBuf::from("."))
                            .to_string_lossy()
                            .to_string();
                        let default_workspace = Workspace {
                            name: Path::new(&current_dir)
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| "Workspace Root".to_string()),
                            path: current_dir.clone(),
                        };
                        config.workspaces.push(default_workspace);
                        config.active_path = current_dir;
                    }
                }
                config.save()?;
                Ok(serde_json::json!({ "success": true }))
            }
            "workspaces.set_active" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                let mut config = self.workspaces.lock().unwrap();
                if config.workspaces.iter().any(|w| w.path == path_str) {
                    config.active_path = path_str.to_string();
                    config.save()?;
                    Ok(serde_json::json!({ "success": true }))
                } else {
                    Err("Workspace not found in list".to_string())
                }
            }

            // --- File System Methods ---
            // Folders only, for picking a workspace: `path` may be omitted (home),
            // start with `~`, or be relative to home.
            "fs.browse" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).unwrap_or("~");
                let show_hidden = params.get("hidden").and_then(|h| h.as_bool()).unwrap_or(false);
                let dir = expand_user_path(path_str)?;
                let dir = dir
                    .canonicalize()
                    .map_err(|e| format!("Can't open {}: {e}", dir.display()))?;
                if !dir.is_dir() {
                    return Err(format!("Not a folder: {}", dir.display()));
                }
                let mut entries: Vec<(String, Value)> = fs::read_dir(&dir)
                    .map_err(|e| format!("Can't open {}: {e}", dir.display()))?
                    .flatten()
                    .filter_map(|entry| {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if !show_hidden && name.starts_with('.') {
                            return None;
                        }
                        // Follows symlinks, so linked folders show up too.
                        let path = entry.path();
                        if !path.is_dir() {
                            return None;
                        }
                        let is_git = path.join(".git").exists();
                        let value = serde_json::json!({
                            "name": name,
                            "path": path.to_string_lossy(),
                            "is_git": is_git,
                        });
                        Some((name.to_lowercase(), value))
                    })
                    .collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                Ok(serde_json::json!({
                    "path": dir.to_string_lossy(),
                    "parent": dir.parent().map(|p| p.to_string_lossy().to_string()),
                    "home": home_dir().map(|h| h.to_string_lossy().to_string()),
                    "is_git": dir.join(".git").exists(),
                    "entries": entries.into_iter().map(|(_, v)| v).collect::<Vec<_>>(),
                }))
            }
            "fs.list_dir" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                let p = Path::new(path_str);
                let mut entries = Vec::new();
                let dir_entries = fs::read_dir(p).map_err(|e| e.to_string())?;
                for entry in dir_entries {
                    if let Ok(entry) = entry {
                        let meta = entry.metadata().map_err(|e| e.to_string())?;
                        entries.push(serde_json::json!({
                            "name": entry.file_name().to_string_lossy().to_string(),
                            "path": entry.path().to_string_lossy().to_string(),
                            "is_dir": meta.is_dir(),
                            "size": meta.len(),
                        }));
                    }
                }
                Ok(serde_json::json!({ "entries": entries }))
            }
            "fs.read_file" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                let content = fs::read_to_string(path_str).map_err(|e| e.to_string())?;
                Ok(serde_json::json!({ "content": content }))
            }
            "fs.write_file" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                let content = params.get("content").and_then(|c| c.as_str()).ok_or("Missing content")?;
                fs::write(path_str, content).map_err(|e| e.to_string())?;
                Ok(serde_json::json!({ "success": true }))
            }
            "fs.create_file" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                fs::File::create(path_str).map_err(|e| e.to_string())?;
                Ok(serde_json::json!({ "success": true }))
            }
            "fs.create_dir" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                fs::create_dir_all(path_str).map_err(|e| e.to_string())?;
                Ok(serde_json::json!({ "success": true }))
            }
            "fs.rename" => {
                let src = params.get("src").and_then(|p| p.as_str()).ok_or("Missing src")?;
                let dst = params.get("dst").and_then(|p| p.as_str()).ok_or("Missing dst")?;
                fs::rename(src, dst).map_err(|e| e.to_string())?;
                Ok(serde_json::json!({ "success": true }))
            }
            "fs.delete" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                let recursive = params.get("recursive").and_then(|r| r.as_bool()).unwrap_or(false);
                let p = Path::new(path_str);
                if p.is_dir() {
                    if recursive {
                        fs::remove_dir_all(p).map_err(|e| e.to_string())?;
                    } else {
                        fs::remove_dir(p).map_err(|e| e.to_string())?;
                    }
                } else {
                    fs::remove_file(p).map_err(|e| e.to_string())?;
                }
                Ok(serde_json::json!({ "success": true }))
            }

            // --- PTY Methods ---
            "pty.spawn" => {
                let cwd_str = params.get("cwd").and_then(|c| c.as_str());
                let command_args: Option<Vec<String>> = params.get("command")
                    .and_then(|c| c.as_array())
                    .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect());
                let cols = params.get("cols").and_then(|c| c.as_u64()).map(|c| c as usize).unwrap_or(DEFAULT_COLS);
                let rows = params.get("rows").and_then(|r| r.as_u64()).map(|r| r as usize).unwrap_or(DEFAULT_ROWS);
                let id = self.spawn_pty(command_args, cwd_str, cols, rows)?;
                Ok(serde_json::json!({ "pty_id": id }))
            }
            "pty.write" => {
                let pty_id = params.get("pty_id").and_then(|p| p.as_str()).ok_or("Missing pty_id")?;
                let input = params.get("input").and_then(|i| i.as_str()).ok_or("Missing input")?;
                let pty = self.session(pty_id).ok_or("PTY session not found")?;
                pty.write_input(input.as_bytes().to_vec())?;
                Ok(serde_json::json!({ "success": true }))
            }
            "pty.read" => {
                let pty_id = params.get("pty_id").and_then(|p| p.as_str()).ok_or("Missing pty_id")?;
                let since = params.get("since").and_then(|s| s.as_u64());
                let pty = self.session(pty_id).ok_or("PTY session not found")?;
                Ok(pty.read_rpc(since))
            }
            "pty.resize" => {
                let pty_id = params.get("pty_id").and_then(|p| p.as_str()).ok_or("Missing pty_id")?;
                let cols = params.get("cols").and_then(|c| c.as_u64()).ok_or("Missing cols")?;
                let rows = params.get("rows").and_then(|r| r.as_u64()).ok_or("Missing rows")?;
                let pty = self.session(pty_id).ok_or("PTY session not found")?;
                pty.resize_from_rpc(cols.min(u16::MAX as u64) as u16, rows.min(u16::MAX as u64) as u16)?;
                Ok(serde_json::json!({ "success": true }))
            }
            "pty.close" => {
                let pty_id = params.get("pty_id").and_then(|p| p.as_str()).ok_or("Missing pty_id")?;
                let removed = self.ptys.lock().unwrap().remove(pty_id);
                match removed {
                    Some(session) => {
                        session.terminate();
                        self.bus.bump();
                        Ok(serde_json::json!({ "success": true }))
                    }
                    None => Err("PTY session not found".to_string()),
                }
            }
            "pty.list" => {
                Ok(serde_json::json!({ "instance": self.instance, "sessions": self.session_list() }))
            }

            // --- Agent Chat Methods ---
            "chat.agents" => Ok(serde_json::json!({ "agents": chat::agents_info() })),
            "chat.start" => self.start_chat(&params),
            "chat.list" => Ok(serde_json::json!({ "instance": self.instance, "chats": self.chat_list() })),
            "chat.send" => {
                let text = params.get("text").and_then(|t| t.as_str()).ok_or("Missing text")?;
                self.chat(chat_id(&params)?)?.send_prompt(text)?;
                Ok(serde_json::json!({ "success": true }))
            }
            "chat.answer" => {
                let request = params.get("request_id").and_then(|r| r.as_str()).ok_or("Missing request_id")?;
                let option = params.get("option").and_then(|o| o.as_str()).ok_or("Missing option")?;
                self.chat(chat_id(&params)?)?.answer(request, option)?;
                Ok(serde_json::json!({ "success": true }))
            }
            "chat.interrupt" => {
                self.chat(chat_id(&params)?)?.interrupt()?;
                Ok(serde_json::json!({ "success": true }))
            }
            "chat.set_mode" => {
                let mode = params.get("mode").and_then(|m| m.as_str()).ok_or("Missing mode")?;
                self.chat(chat_id(&params)?)?.set_mode(mode)?;
                Ok(serde_json::json!({ "success": true }))
            }
            "chat.read" => {
                let since = params.get("since").and_then(|s| s.as_u64());
                Ok(self.chat(chat_id(&params)?)?.read(since))
            }
            "chat.switch" => self.switch_chat(&params),
            "chat.close" => {
                let id = chat_id(&params)?;
                let removed = self.chats.lock().unwrap().remove(id).ok_or("Chat not found")?;
                if let Some(pty_id) = removed.terminate() {
                    self.close_pty(&pty_id, &[]);
                }
                self.bus.bump();
                Ok(serde_json::json!({ "success": true }))
            }

            // --- Git Methods ---
            "git.status" => {
                let cwd = params.get("cwd").and_then(|c| c.as_str()).ok_or("Missing cwd")?;
                let is_git = std::process::Command::new("git")
                    .arg("rev-parse")
                    .arg("--is-inside-work-tree")
                    .current_dir(cwd)
                    .output()
                    .map_err(|e| e.to_string())?;

                if !is_git.status.success() {
                    return Err("Not a git repository".to_string());
                }

                let branch_output = std::process::Command::new("git")
                    .arg("rev-parse")
                    .arg("--abbrev-ref")
                    .arg("HEAD")
                    .current_dir(cwd)
                    .output()
                    .map_err(|e| e.to_string())?;

                let branch = if branch_output.status.success() {
                    String::from_utf8_lossy(&branch_output.stdout).trim().to_string()
                } else {
                    "HEAD".to_string()
                };

                let mut files = Vec::new();
                let status_output = std::process::Command::new("git")
                    .arg("status")
                    .arg("--porcelain")
                    .current_dir(cwd)
                    .output()
                    .map_err(|e| e.to_string())?;

                if status_output.status.success() {
                    let stdout = String::from_utf8_lossy(&status_output.stdout);
                    for line in stdout.lines() {
                        if line.len() > 3 {
                            let status = line[0..2].trim().to_string();
                            let path = line[3..].to_string();
                            files.push(serde_json::json!({
                                "status": status,
                                "path": path
                            }));
                        }
                    }
                }

                Ok(serde_json::json!({
                    "branch": branch,
                    "files": files
                }))
            }
            "git.diff" => {
                let cwd = params.get("cwd").and_then(|c| c.as_str()).ok_or("Missing cwd")?;
                let path = params.get("path").and_then(|p| p.as_str());

                let mut args = vec!["diff"];
                if let Some(ref file_path) = path {
                    args.push("--");
                    args.push(file_path);
                }

                let diff_output = std::process::Command::new("git")
                    .args(&args)
                    .current_dir(cwd)
                    .output()
                    .map_err(|e| e.to_string())?;

                let stdout = String::from_utf8_lossy(&diff_output.stdout).into_owned();
                Ok(serde_json::json!({ "diff": stdout }))
            }
            "git.add" => {
                let cwd = params.get("cwd").and_then(|c| c.as_str()).ok_or("Missing cwd")?;
                let path = params.get("path").and_then(|p| p.as_str()).unwrap_or(".");

                let add_output = std::process::Command::new("git")
                    .arg("add")
                    .arg(path)
                    .current_dir(cwd)
                    .output()
                    .map_err(|e| e.to_string())?;

                if add_output.status.success() {
                    Ok(serde_json::json!({ "success": true }))
                } else {
                    Err(String::from_utf8_lossy(&add_output.stderr).into_owned())
                }
            }
            "git.commit" => {
                let cwd = params.get("cwd").and_then(|c| c.as_str()).ok_or("Missing cwd")?;
                let message = params.get("message").and_then(|m| m.as_str()).ok_or("Missing message")?;

                let commit_output = std::process::Command::new("git")
                    .arg("commit")
                    .arg("-m")
                    .arg(message)
                    .current_dir(cwd)
                    .output()
                    .map_err(|e| e.to_string())?;

                if commit_output.status.success() {
                    Ok(serde_json::json!({ "success": true }))
                } else {
                    Err(String::from_utf8_lossy(&commit_output.stderr).into_owned())
                }
            }
            "git.push" => {
                let cwd = params.get("cwd").and_then(|c| c.as_str()).ok_or("Missing cwd")?;

                let push_output = std::process::Command::new("git")
                    .arg("push")
                    .current_dir(cwd)
                    .output()
                    .map_err(|e| e.to_string())?;

                if push_output.status.success() {
                    Ok(serde_json::json!({ "success": true }))
                } else {
                    Err(String::from_utf8_lossy(&push_output.stderr).into_owned())
                }
            }

            // --- LSP Methods ---
            "lsp.start" => {
                let cwd = params.get("cwd").and_then(|c| c.as_str()).ok_or("Missing cwd")?;
                let command_args: Vec<String> = params.get("command")
                    .and_then(|c| c.as_array())
                    .ok_or("Missing or invalid command arguments list")?
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();

                let id = self.next_lsp_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst).to_string();
                let session = LspSession::start(&command_args, Path::new(cwd))?;
                
                // Perform LSP handshake initialize
                let init_params = serde_json::json!({
                    "processId": std::process::id(),
                    "rootPath": cwd,
                    "rootUri": format!("file://{}", cwd),
                    "capabilities": {
                        "textDocument": {
                            "completion": {
                                "completionItem": {
                                    "snippetSupport": true
                                }
                            }
                        }
                    }
                });

                session.send_request("initialize", init_params)?;
                session.send_notification("initialized", serde_json::json!({}))?;

                self.lsps.lock().unwrap().insert(id.clone(), session);
                Ok(serde_json::json!({ "lsp_id": id }))
            }
            "lsp.request" => {
                let lsp_id = params.get("lsp_id").and_then(|p| p.as_str()).ok_or("Missing lsp_id")?;
                let lsp_method = params.get("method").and_then(|m| m.as_str()).ok_or("Missing method")?;
                let req_params = params.get("params").cloned().unwrap_or(Value::Null);

                let lsps = self.lsps.lock().unwrap();
                let lsp = lsps.get(lsp_id).ok_or("LSP session not found")?;
                let resp = lsp.send_request(lsp_method, req_params)?;
                Ok(resp)
            }
            "lsp.notify" => {
                let lsp_id = params.get("lsp_id").and_then(|p| p.as_str()).ok_or("Missing lsp_id")?;
                let lsp_method = params.get("method").and_then(|m| m.as_str()).ok_or("Missing method")?;
                let req_params = params.get("params").cloned().unwrap_or(Value::Null);

                let lsps = self.lsps.lock().unwrap();
                let lsp = lsps.get(lsp_id).ok_or("LSP session not found")?;
                lsp.send_notification(lsp_method, req_params)?;
                Ok(serde_json::json!({ "success": true }))
            }
            "lsp.get_diagnostics" => {
                let lsp_id = params.get("lsp_id").and_then(|p| p.as_str()).ok_or("Missing lsp_id")?;
                let lsps = self.lsps.lock().unwrap();
                let lsp = lsps.get(lsp_id).ok_or("LSP session not found")?;
                let diags = lsp.get_diagnostics();
                Ok(serde_json::to_value(&diags).map_err(|e| e.to_string())?)
            }

            _ => Err(format!("Unknown method: {}", method)),
        }
    }
}

/// Agent lifecycle callbacks: `POST /hook/<pty_id>/<token>/<event>`, where the
/// prefix is the session's `GHOST_MUX_HOOK_URL`. Without auth, the older
/// `/hook/<pty_id>/<event>` form is accepted too. The event may also be given
/// as `eventType` in a JSON body.
fn chat_id(params: &Value) -> Result<&str, String> {
    params.get("chat_id").and_then(|c| c.as_str()).ok_or_else(|| "Missing chat_id".to_string())
}

fn handle_hook(path: &str, req_body: &str, server_state: &ServerState) -> Result<(), (u16, String)> {
    let bad = |msg: &str| (400u16, msg.to_string());
    let path = path.split('?').next().unwrap_or(path);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.first() != Some(&"hook") {
        return Err(bad("Not a hook endpoint"));
    }
    let pty_id = segments.get(1).ok_or_else(|| bad("Missing terminal/pty id in hook path"))?;
    let pty = server_state
        .session(pty_id)
        .ok_or_else(|| (404, format!("PTY session {} not found for hook", pty_id)))?;

    let event_segment = match segments.get(2) {
        Some(token) if crypto::constant_time_eq(token.as_bytes(), pty.hook_token.as_bytes()) => segments.get(3),
        other if !server_state.auth.enabled => other,
        _ => return Err((403, "Missing or wrong hook token".to_string())),
    };
    let mut event = event_segment.map(|s| s.to_string());
    if event.is_none() && !req_body.trim().is_empty() {
        if let Ok(v) = serde_json::from_str::<Value>(req_body) {
            event = v.get("eventType").and_then(|x| x.as_str()).map(|s| s.to_string());
        }
    }
    let event_name = event.ok_or_else(|| bad("Missing hook event type"))?;
    // Events we don't track (e.g. tool use noise) are accepted and ignored.
    if let Some(normalized) = normalize_event(&event_name) {
        if let Some(kind) = pty.set_agent_event(normalized) {
            server_state.notify(&pty, kind);
        }
    }
    Ok(())
}

/// The web dashboard, built into `web/dist` by `npm run build` in `web/`.
const STATIC_FILES: &[(&str, &str, &[u8])] = &[
    ("index.html", "text/html; charset=utf-8", include_bytes!("../../web/dist/index.html")),
    ("app.js", "application/javascript", include_bytes!("../../web/dist/app.js")),
    ("style.css", "text/css", include_bytes!("../../web/dist/style.css")),
    ("sw.js", "application/javascript", include_bytes!("../../web/dist/sw.js")),
    ("manifest.webmanifest", "application/manifest+json", include_bytes!("../../web/dist/manifest.webmanifest")),
    ("favicon.svg", "image/svg+xml", include_bytes!("../../web/dist/favicon.svg")),
    ("icon-192.png", "image/png", include_bytes!("../../web/dist/icon-192.png")),
    ("icon-512.png", "image/png", include_bytes!("../../web/dist/icon-512.png")),
    ("apple-touch-icon.png", "image/png", include_bytes!("../../web/dist/apple-touch-icon.png")),
];

// HTTP Connection handling
fn handle_connection(mut stream: TcpStream, server_state: Arc<ServerState>) {
    let mut reader = BufReader::new(&mut stream);
    let mut headers = Vec::new();
    let mut content_length = 0;
    let mut is_post = false;
    let mut is_options = false;
    let mut is_get = false;
    let mut path = String::new();

    loop {
        let mut line = String::new();
        if let Err(_) = reader.read_line(&mut line) {
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        headers.push(line.clone());

        if line.starts_with("POST ") {
            is_post = true;
            if let Some(p) = line.split_whitespace().nth(1) {
                path = p.to_string();
            }
        } else if line.starts_with("GET ") {
            is_get = true;
            if let Some(p) = line.split_whitespace().nth(1) {
                path = p.to_string();
            }
        } else if line.starts_with("OPTIONS ") {
            is_options = true;
            if let Some(p) = line.split_whitespace().nth(1) {
                path = p.to_string();
            }
        }
        if line.to_lowercase().starts_with("content-length:") {
            if let Some(len_str) = line.split(':').nth(1) {
                if let Ok(len) = len_str.trim().parse::<usize>() {
                    content_length = len;
                }
            }
        }
    }

    if is_options {
        let response = "HTTP/1.1 200 OK\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: POST, GET, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\nContent-Length: 0\r\n\r\n";
        let _ = stream.write_all(response.as_bytes());
        return;
    }

    let request_info = RequestInfo { headers: &headers };

    if is_get {
        let file_path = path.split('?').next().unwrap_or("/");

        if file_path == "/auth/status" {
            let reply = server_state.auth.handle(file_path, &request_info, &Value::Null);
            send_reply(stream, reply.status, &reply.body, reply.set_cookie.as_deref());
            return;
        }

        if file_path == "/ws" || file_path == "/events" || file_path == "/chat" {
            let authorized = server_state.auth.authenticate(&request_info).is_some();
            let leftover = reader.buffer().to_vec();
            let Some(key) = header_value(&headers, "sec-websocket-key") else {
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 27\r\n\r\nExpected a WebSocket upgrade");
                return;
            };
            let (conn, ws_reader) = match ws::accept(stream, &key, leftover) {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("WebSocket handshake error: {}", e);
                    return;
                }
            };
            if !authorized {
                // Upgrading first lets the page tell "log in again" from "server down".
                let _ = conn.send_text(r#"{"type":"error","code":"unauthorized"}"#);
                conn.close(CLOSE_UNAUTHORIZED, "login required");
                return;
            }

            if file_path == "/events" {
                serve_events(conn, ws_reader, server_state);
                return;
            }

            if file_path == "/chat" {
                let since = query_param(&path, "since").and_then(|s| s.parse::<u64>().ok());
                match query_param(&path, "chat_id").and_then(|id| server_state.chat(&id).ok()) {
                    Some(session) => chat::serve_chat(conn, ws_reader, session, since),
                    None => {
                        let _ = conn.send_text(r#"{"type":"error","code":"not_found"}"#);
                        conn.close(sessions::CLOSE_NOT_FOUND, "chat not found");
                    }
                }
                return;
            }

            let pty_id = query_param(&path, "pty_id");
            let since = query_param(&path, "since").and_then(|s| s.parse::<u64>().ok());
            let replay = query_param(&path, "replay").and_then(|s| s.parse::<usize>().ok());
            match pty_id.as_deref().and_then(|id| server_state.session(id)) {
                Some(session) => {
                    let viewer = server_state.next_viewer_id.fetch_add(1, Ordering::SeqCst);
                    let instance = server_state.instance.clone();
                    sessions::serve_terminal(conn, ws_reader, session, viewer, since, replay, &instance);
                }
                None => {
                    let _ = conn.send_text(r#"{"type":"error","code":"not_found"}"#);
                    conn.close(sessions::CLOSE_NOT_FOUND, "session not found");
                }
            }
            return;
        }

        let target_file = match file_path {
            "/" | "/index.html" => "index.html",
            other => other.strip_prefix('/').unwrap_or(other),
        };
        match STATIC_FILES.iter().find(|(name, _, _)| *name == target_file) {
            Some((_, mime, content)) => send_file_response(stream, 200, "OK", mime, content),
            None => send_html_response(stream, 404, "Not Found", "<h1>404 Not Found</h1>"),
        }
        return;
    }

    if !is_post {
        send_response(stream, 405, "Method Not Allowed", &serde_json::json!({ "error": "Only POST, GET or OPTIONS methods are supported" }));
        return;
    }

    let mut body_buf = vec![0u8; content_length];
    if content_length > 0 {
        if let Err(_) = reader.read_exact(&mut body_buf) {
            send_response(stream, 400, "Bad Request", &serde_json::json!({ "error": "Failed to read request body" }));
            return;
        }
    }

    let req_body = String::from_utf8_lossy(&body_buf);

    // Agent lifecycle hooks authenticate with the session's hook token instead.
    if path.starts_with("/hook/") {
        match handle_hook(&path, &req_body, &server_state) {
            Ok(_) => send_reply(stream, 200, &serde_json::json!({ "success": true }), None),
            Err((code, err)) => send_reply(stream, code, &serde_json::json!({ "error": err }), None),
        }
        return;
    }

    let json_body: Value = serde_json::from_slice(&body_buf).unwrap_or(Value::Null);
    let route = path.split('?').next().unwrap_or(&path);
    if route.starts_with("/auth/") {
        let reply = server_state.auth.handle(route, &request_info, &json_body);
        send_reply(stream, reply.status, &reply.body, reply.set_cookie.as_deref());
        return;
    }

    if server_state.auth.authenticate(&request_info).is_none() {
        send_reply(stream, 401, &serde_json::json!({ "status": "error", "error": "Not logged in", "code": "unauthorized" }), None);
        return;
    }

    if route.starts_with("/push/") {
        let (code, body) = handle_push(route, &request_info, &json_body, &server_state);
        send_reply(stream, code, &body, None);
        return;
    }

    // Standard RPC API Endpoint
    let req_val: Value = match serde_json::from_slice(&body_buf) {
        Ok(v) => v,
        Err(e) => {
            send_response(stream, 400, "Bad Request", &serde_json::json!({ "error": format!("Invalid JSON: {}", e) }));
            return;
        }
    };

    let method = match req_val.get("method").and_then(|m| m.as_str()) {
        Some(m) => m,
        None => {
            send_response(stream, 400, "Bad Request", &serde_json::json!({ "error": "Missing 'method' field" }));
            return;
        }
    };

    let params = req_val.get("params").cloned().unwrap_or(Value::Null);
    let result = server_state.execute_method(method, params);

    match result {
        Ok(res) => {
            send_response(stream, 200, "OK", &serde_json::json!({
                "status": "success",
                "result": res
            }));
        }
        Err(err) => {
            send_response(stream, 500, "Internal Error", &serde_json::json!({
                "status": "error",
                "error": err
            }));
        }
    }
}

/// `/push/*`: Web Push setup for the logged-in user's devices.
fn handle_push(route: &str, req: &RequestInfo, body: &Value, state: &ServerState) -> (u16, Value) {
    let ok = |v: Value| (200, v);
    let err = |code: u16, msg: &str| (code, serde_json::json!({ "status": "error", "error": msg }));
    let endpoint = body
        .get("endpoint")
        .or_else(|| body.get("subscription").and_then(|s| s.get("endpoint")))
        .and_then(|e| e.as_str())
        .unwrap_or("")
        .to_string();
    match route {
        "/push/config" => {
            let Some(vapid) = state.auth.vapid(state.notifier.vapid_subject.clone()) else {
                return err(500, "push key unavailable");
            };
            let subscribed = !endpoint.is_empty() && state.auth.push_subscriptions().iter().any(|s| s.endpoint == endpoint);
            ok(serde_json::json!({ "status": "success", "public_key": vapid.public_key(), "subscribed": subscribed }))
        }
        "/push/subscribe" => {
            let sub = body.get("subscription").unwrap_or(&Value::Null);
            let key = |name: &str| sub.get("keys").and_then(|k| k.get(name)).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let label = body
                .get("label")
                .and_then(|l| l.as_str())
                .map(|l| l.chars().take(60).collect())
                .unwrap_or_else(|| req.header("user-agent").unwrap_or_default().chars().take(60).collect());
            let subscription = push::Subscription {
                endpoint,
                p256dh: key("p256dh"),
                auth: key("auth"),
                label,
                created_at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            };
            match state.auth.add_subscription(subscription) {
                Ok(()) => ok(serde_json::json!({ "status": "success" })),
                Err(e) => err(400, &e),
            }
        }
        "/push/unsubscribe" => {
            state.auth.remove_subscription(&endpoint);
            ok(serde_json::json!({ "status": "success" }))
        }
        "/push/test" => {
            let Some(vapid) = state.auth.vapid(state.notifier.vapid_subject.clone()) else {
                return err(500, "push key unavailable");
            };
            let Some(sub) = state.auth.push_subscriptions().into_iter().find(|s| s.endpoint == endpoint) else {
                return err(404, "This device is not subscribed");
            };
            let payload = serde_json::json!({
                "title": "Ghost-mux notifications work",
                "body": "You'll hear from this server when an agent finishes or needs you.",
                "kind": "test",
                "tag": "ghost-mux-test",
                "url": "/",
            })
            .to_string();
            match push::send(&vapid, &sub, payload.as_bytes(), "normal") {
                Ok(()) => ok(serde_json::json!({ "status": "success" })),
                Err(push::SendError::Gone) => {
                    state.auth.remove_subscription(&sub.endpoint);
                    err(410, "The push service says this subscription has expired; enable notifications again")
                }
                Err(push::SendError::Other(e)) => err(502, &e),
            }
        }
        _ => err(404, "Unknown push endpoint"),
    }
}

fn status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        410 => "Gone",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Error",
    }
}

/// A JSON response that must not be cached, optionally setting a cookie.
fn send_reply(mut stream: TcpStream, code: u16, body: &Value, set_cookie: Option<&str>) {
    let body_str = body.to_string();
    let cookie = set_cookie.map(|c| format!("Set-Cookie: {c}\r\n")).unwrap_or_default();
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n{}Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\n\r\n{}",
        code, status_text(code), body_str.len(), cookie, body_str
    );
    let _ = stream.write_all(response.as_bytes());
}

fn send_response(mut stream: TcpStream, status_code: u16, status_text: &str, body: &Value) {
    let body_str = match serde_json::to_string(body) {
        Ok(s) => s,
        Err(_) => "{\"status\":\"error\",\"error\":\"Serialization failure\"}".to_string(),
    };
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type, Authorization\r\n\r\n{}",
        status_code, status_text, body_str.len(), body_str
    );
    let _ = stream.write_all(response.as_bytes());
}

fn send_file_response(mut stream: TcpStream, status_code: u16, status_text: &str, mime_type: &str, content: &[u8]) {
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-cache\r\nX-Content-Type-Options: nosniff\r\n\r\n",
        status_code, status_text, mime_type, content.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(content);
}

fn send_html_response(mut stream: TcpStream, status_code: u16, status_text: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n{}",
        status_code, status_text, body.len(), body
    );
    let _ = stream.write_all(response.as_bytes());
}

use auth::header_value;

/// A query-string parameter of the request path (values here are plain ids and numbers).
fn query_param(path: &str, name: &str) -> Option<String> {
    let query = path.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| value.to_string())
    })
}

/// `/events`: sends the full session list whenever it changes, so every open tab
/// sees sessions appear, end, or change agent state without polling.
fn serve_events(conn: Arc<ws::WsConn>, mut reader: ws::WsReader, state: Arc<ServerState>) {
    let bus = state.bus.clone();
    let watch_conn = conn.clone();
    let watch_bus = bus.clone();
    let watcher = thread::spawn(move || {
        while let Ok(message) = reader.next() {
            if matches!(message, ws::Incoming::Close) {
                break;
            }
        }
        watch_conn.shutdown();
        watch_bus.wake();
    });

    let mut seen: Option<u64> = None;
    // Only notifications raised after this tab connected.
    let mut last_note = bus.last_note_id();
    loop {
        let version = bus.version();
        let notes = bus.notes_after(last_note);
        if let Some(newest) = notes.last().and_then(|n| n["id"].as_u64()) {
            last_note = newest;
        }
        if notes.iter().any(|note| conn.send_text(&note.to_string()).is_err()) {
            break;
        }
        let message = if seen != Some(version) {
            seen = Some(version);
            serde_json::json!({
                "type": "sessions",
                "instance": state.instance,
                "sessions": state.session_list(),
                "chats": state.chat_list(),
            })
            .to_string()
        } else {
            r#"{"type":"hb"}"#.to_string()
        };
        if conn.send_text(&message).is_err() {
            break;
        }
        let changed = bus.wait_for_change(version, HEARTBEAT, || conn.is_closed());
        if conn.is_closed() {
            break;
        }
        if changed != version {
            // Let a burst of changes (spawn + attach + resize) settle into one update.
            thread::sleep(Duration::from_millis(30));
        }
    }
    conn.shutdown();
    let _ = watcher.join();
}


const USAGE: &str = "ghost-mux-server [options]

  -p, --port <port>          Port to listen on (default 3030)
  -h, --host <addr>          Address to bind (default 127.0.0.1)
      --data-dir <dir>       Where the access key, passkeys and push subscriptions
                             are kept (default ~/.ghost-mux/server)
      --access-key <key>     Use this access key instead of the stored one
                             (also GHOST_MUX_ACCESS_KEY)
      --reset-access-key     Make a new access key and sign every browser out
      --no-auth              Serve without any login (only on a trusted network!)
      --vapid-subject <uri>  Contact for push services, mailto: or https:
                             (also GHOST_MUX_VAPID_SUBJECT)
      --no-agent-hooks       Don't install agent lifecycle hooks (Claude Code,
                             Gemini, Cursor, OpenCode, Pi) on start
      --help                 Show this help
";

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Resolves a path typed by a person: `~` and `~/…` mean the home folder, and a
/// relative path is taken from home (the server's own working folder means
/// nothing to someone on a phone).
fn expand_user_path(input: &str) -> Result<PathBuf, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("Missing path".to_string());
    }
    let home = || home_dir().ok_or_else(|| "The home folder is unknown".to_string());
    if input == "~" {
        return home();
    }
    if let Some(rest) = input.strip_prefix("~/") {
        return Ok(home()?.join(rest));
    }
    let path = Path::new(input);
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(home()?.join(path))
    }
}

fn default_data_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".ghost-mux").join("server"))
        .unwrap_or_else(|| PathBuf::from(".ghost-mux-server"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut port = 3030;
    let mut host = "127.0.0.1".to_string();
    let mut data_dir = std::env::var_os("GHOST_MUX_DATA_DIR").map(PathBuf::from).unwrap_or_else(default_data_dir);
    let mut access_key = std::env::var("GHOST_MUX_ACCESS_KEY").ok();
    let mut reset_key = false;
    let mut auth_enabled = true;
    let mut install_hooks = true;
    let mut vapid_subject =
        std::env::var("GHOST_MUX_VAPID_SUBJECT").unwrap_or_else(|_| "mailto:ghost-mux@example.com".to_string());

    let mut i = 1;
    let value = |i: &mut usize| -> Option<String> {
        *i += 1;
        args.get(*i).cloned()
    };
    while i < args.len() {
        match args[i].as_str() {
            "--port" | "-p" => {
                if let Some(p) = value(&mut i).and_then(|v| v.parse::<u16>().ok()) {
                    port = p;
                }
            }
            "--host" | "-h" => {
                if let Some(h) = value(&mut i) {
                    host = h;
                }
            }
            "--data-dir" => {
                if let Some(d) = value(&mut i) {
                    data_dir = PathBuf::from(d);
                }
            }
            "--access-key" => access_key = value(&mut i),
            "--reset-access-key" => reset_key = true,
            "--no-auth" => auth_enabled = false,
            "--no-agent-hooks" => install_hooks = false,
            "--vapid-subject" => {
                if let Some(v) = value(&mut i) {
                    vapid_subject = v;
                }
            }
            "--help" => {
                print!("{USAGE}");
                return;
            }
            other => eprintln!("Ignoring unknown argument {other:?} (see --help)"),
        }
        i += 1;
    }

    let auth = match Auth::open(AuthOptions { enabled: auth_enabled, data_dir, access_key, reset_key }) {
        Ok(auth) => Arc::new(auth),
        Err(e) => {
            eprintln!("Cannot load server state: {e}");
            std::process::exit(1);
        }
    };

    if install_hooks {
        match agent_hooks::install(&agent_hooks::default_targets()) {
            Ok(()) => println!("Agent hooks installed (~/.ghost-mux/hooks/notify.sh); --no-agent-hooks skips this"),
            Err(e) => eprintln!("Could not install agent hooks: {e}"),
        }
    }

    let listener_addr = format!("{}:{}", host, port);
    let listener = TcpListener::bind(&listener_addr).expect("Failed to bind TCP listener");
    println!("Headless IDE server running on http://{}", listener_addr);

    let browse_host = match host.as_str() {
        "0.0.0.0" | "::" | "[::]" => "127.0.0.1".to_string(),
        other => other.to_string(),
    };
    if auth.enabled {
        let key = auth.access_key();
        println!();
        println!("  Access key: {key}");
        println!("  Open:       http://{browse_host}:{port}/#key={key}");
        println!("  (kept in {}; --reset-access-key replaces it)", auth.state_path().display());
        println!();
        println!("  Phones need HTTPS for login with Face ID / fingerprint, install to home screen");
        println!("  and notifications, e.g. `tailscale serve --bg {port}` or a Cloudflare tunnel.");
    } else {
        println!("WARNING: --no-auth: anyone who can reach this address gets a shell.");
    }

    let hook_host = match host.as_str() {
        "0.0.0.0" | "::" | "[::]" | "localhost" => "127.0.0.1".to_string(),
        other => other.to_string(),
    };
    let state = Arc::new(ServerState::new(port, hook_host, auth, vapid_subject));

    for stream in listener.incoming() {
        if let Ok(stream) = stream {
            let state_clone = state.clone();
            thread::spawn(move || {
                handle_connection(stream, state_clone);
            });
        }
    }
}

// --- Automated Test Cases Module ---
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    // Helper to send HTTP request
    fn post_rpc(port: u16, method: &str, params: Value) -> Value {
        let payload = serde_json::json!({
            "method": method,
            "params": params
        });
        let body = serde_json::to_string(&payload).unwrap();
        let request = format!(
            "POST /api HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            port, body.len(), body
        );

        let mut stream = None;
        for _ in 0..50 {
            if let Ok(s) = TcpStream::connect(format!("127.0.0.1:{}", port)) {
                stream = Some(s);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let mut stream = stream.expect("Failed to connect to test server");
        stream.write_all(request.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let mut content_len = 0;
        
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            if line.trim().is_empty() {
                break;
            }
            if line.to_lowercase().starts_with("content-length:") {
                content_len = line.split(':').nth(1).unwrap().trim().parse::<usize>().unwrap();
            }
        }

        let mut body_buf = vec![0u8; content_len];
        reader.read_exact(&mut body_buf).unwrap();
        serde_json::from_slice(&body_buf).unwrap()
    }

    // Helper to spin up a server instance on a random port for testing
    fn spawn_test_server() -> u16 {
        spawn_test_server_with(false).0
    }

    /// A server with its own throwaway state; with `auth`, the key is "test-key".
    fn spawn_test_server_with(auth: bool) -> (u16, Arc<ServerState>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = std::env::temp_dir().join(format!("ghost_mux_server_state_{}_{}", std::process::id(), port));
        let auth = Arc::new(Auth::for_tests(auth, &dir, "test-key"));
        let state = Arc::new(ServerState::new(port, "127.0.0.1".into(), auth, "mailto:test@example.com".into()));
        let shared = state.clone();
        
        thread::spawn(move || {
            for stream in listener.incoming() {
                if let Ok(stream) = stream {
                    let state_clone = state.clone();
                    thread::spawn(move || {
                        handle_connection(stream, state_clone);
                    });
                }
            }
        });
        (port, shared)
    }

    #[test]
    fn test_file_system_operations() {
        let port = spawn_test_server();
        let tmp_dir = std::env::temp_dir().join(format!("ghost_mux_test_{}", port));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        // 1. Create a file
        let test_file = tmp_dir.join("hello.txt");
        let create_res = post_rpc(port, "fs.create_file", serde_json::json!({
            "path": test_file.to_string_lossy().to_string()
        }));
        assert_eq!(create_res.get("status").unwrap().as_str().unwrap(), "success");

        // 2. Write to the file
        let write_res = post_rpc(port, "fs.write_file", serde_json::json!({
            "path": test_file.to_string_lossy().to_string(),
            "content": "Hello Headless IDE!"
        }));
        assert_eq!(write_res.get("status").unwrap().as_str().unwrap(), "success");

        // 3. Read from the file
        let read_res = post_rpc(port, "fs.read_file", serde_json::json!({
            "path": test_file.to_string_lossy().to_string()
        }));
        assert_eq!(read_res.get("status").unwrap().as_str().unwrap(), "success");
        let content = read_res.get("result").unwrap().get("content").unwrap().as_str().unwrap();
        assert_eq!(content, "Hello Headless IDE!");

        // 4. List directory entries
        let list_res = post_rpc(port, "fs.list_dir", serde_json::json!({
            "path": tmp_dir.to_string_lossy().to_string()
        }));
        assert_eq!(list_res.get("status").unwrap().as_str().unwrap(), "success");
        let entries = list_res.get("result").unwrap().get("entries").unwrap().as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].get("name").unwrap().as_str().unwrap(), "hello.txt");

        // Cleanup
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_pty_spawning_and_screen() {
        let port = spawn_test_server();

        // 1. Spawn PTY
        let spawn_res = post_rpc(port, "pty.spawn", serde_json::json!({
            "cols": 80,
            "rows": 24
        }));
        assert_eq!(spawn_res.get("status").unwrap().as_str().unwrap(), "success");
        let pty_id = spawn_res.get("result").unwrap().get("pty_id").unwrap().as_str().unwrap();

        // 2. Write command "echo 'headless'" into PTY
        let write_res = post_rpc(port, "pty.write", serde_json::json!({
            "pty_id": pty_id,
            "input": "echo 'headless'\n"
        }));
        assert_eq!(write_res.get("status").unwrap().as_str().unwrap(), "success");

        // 3. Poll PTY output until command output appears or timeout
        let mut found = false;
        let mut accumulated = String::new();
        for _ in 0..30 {
            let read_res = post_rpc(port, "pty.read", serde_json::json!({
                "pty_id": pty_id
            }));
            if read_res.get("status").and_then(|s| s.as_str()) == Some("success") {
                if let Some(output) = read_res.get("result").and_then(|r| r.get("output")).and_then(|o| o.as_str()) {
                    accumulated.push_str(output);
                    if accumulated.contains("headless") {
                        found = true;
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(found, "PTY output did not contain word 'headless'. Output: {:?}", accumulated);

        // 4. Test agent hook triggering
        let hook_request = format!(
            "POST /hook/{}/Start HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            pty_id
        );
        let mut stream = None;
        for _ in 0..50 {
            if let Ok(s) = TcpStream::connect(format!("127.0.0.1:{}", port)) {
                stream = Some(s);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let mut stream = stream.expect("Failed to connect to test server");
        stream.write_all(hook_request.as_bytes()).unwrap();
        stream.flush().unwrap();

        // Read response
        let mut hook_res = String::new();
        stream.read_to_string(&mut hook_res).unwrap();
        assert!(hook_res.contains("200 OK"));

        // Read again and verify the agent status is active
        let read_res_2 = post_rpc(port, "pty.read", serde_json::json!({
            "pty_id": pty_id
        }));
        let running_agent = read_res_2.get("result").unwrap().get("running_agent");
        assert_eq!(running_agent.unwrap().as_str().unwrap(), "ActiveAgent");

        // 5. Close PTY
        let close_res = post_rpc(port, "pty.close", serde_json::json!({
            "pty_id": pty_id
        }));
        assert_eq!(close_res.get("status").unwrap().as_str().unwrap(), "success");
    }

    #[test]
    fn test_git_status() {
        let port = spawn_test_server();
        let cwd = std::env::current_dir().unwrap();
        let git_res = post_rpc(port, "git.status", serde_json::json!({
            "cwd": cwd.to_string_lossy().to_string()
        }));
        assert_eq!(git_res.get("status").and_then(|s| s.as_str()), Some("success"));
    }

    #[test]
    fn test_workspace_operations() {
        let port = spawn_test_server();

        // 1. Get initial workspaces list
        let list_res = post_rpc(port, "workspaces.list", serde_json::json!({}));
        assert_eq!(list_res.get("status").unwrap().as_str().unwrap(), "success");
        let result = list_res.get("result").unwrap();
        let workspaces = result.get("workspaces").unwrap().as_array().unwrap();
        assert!(!workspaces.is_empty());
        let active_path = result.get("active_path").unwrap().as_str().unwrap();
        assert!(!active_path.is_empty());

        // 2. Add a new workspace
        let temp_workspace_path = std::env::temp_dir().join(format!("ghost_mux_ws_{}", port));
        let _ = fs::remove_dir_all(&temp_workspace_path);
        fs::create_dir_all(&temp_workspace_path).unwrap();
        let ws_path_str = temp_workspace_path.canonicalize().unwrap().to_string_lossy().to_string();

        let add_res = post_rpc(port, "workspaces.add", serde_json::json!({
            "path": ws_path_str.clone()
        }));
        assert_eq!(add_res.get("status").unwrap().as_str().unwrap(), "success");
        
        // 3. Verify it is active and in list
        let list_res_2 = post_rpc(port, "workspaces.list", serde_json::json!({}));
        let result_2 = list_res_2.get("result").unwrap();
        let workspaces_2 = result_2.get("workspaces").unwrap().as_array().unwrap();
        assert!(workspaces_2.iter().any(|w| w.get("path").unwrap().as_str().unwrap() == ws_path_str));
        let active_path_2 = result_2.get("active_path").unwrap().as_str().unwrap();
        assert_eq!(active_path_2, ws_path_str);

        // 4. Remove workspace
        let remove_res = post_rpc(port, "workspaces.remove", serde_json::json!({
            "path": ws_path_str.clone()
        }));
        assert_eq!(remove_res.get("status").unwrap().as_str().unwrap(), "success");

        // 5. Verify it is no longer in list and active switched
        let list_res_3 = post_rpc(port, "workspaces.list", serde_json::json!({}));
        let result_3 = list_res_3.get("result").unwrap();
        let workspaces_3 = result_3.get("workspaces").unwrap().as_array().unwrap();
        assert!(!workspaces_3.iter().any(|w| w.get("path").unwrap().as_str().unwrap() == ws_path_str));

        let _ = fs::remove_dir_all(&temp_workspace_path);
    }

    #[test]
    fn test_adding_a_workspace_checks_the_folder() {
        let port = spawn_test_server();
        let root = std::env::temp_dir().join(format!("ghost_mux_pick_{}", port));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("repo/.git")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::create_dir_all(root.join("Beta")).unwrap();
        fs::write(root.join("notes.txt"), "x").unwrap();
        let root = root.canonicalize().unwrap();
        let path = |p: &Path| p.to_string_lossy().to_string();

        // Browsing lists folders only, sorted, hidden ones skipped, repos marked.
        let res = post_rpc(port, "fs.browse", serde_json::json!({ "path": path(&root) }));
        let result = res.get("result").unwrap();
        let names: Vec<(&str, bool)> = result["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap(), e["is_git"].as_bool().unwrap()))
            .collect();
        assert_eq!(names, vec![("Beta", false), ("repo", true)]);
        assert_eq!(result["parent"].as_str(), root.parent().map(path).as_deref());

        // `~` is the home folder.
        let res = post_rpc(port, "fs.browse", serde_json::json!({ "path": "~" }));
        let home = res["result"]["home"].as_str().unwrap().to_string();
        assert_eq!(res["result"]["path"].as_str(), Some(path(&Path::new(&home).canonicalize().unwrap()).as_str()));

        // Typos and files are refused instead of saved as broken workspaces.
        let missing = root.join("nope");
        let res = post_rpc(port, "workspaces.add", serde_json::json!({ "path": path(&missing) }));
        assert_eq!(res["status"], "error", "{res}");
        let res = post_rpc(port, "workspaces.add", serde_json::json!({ "path": path(&root.join("notes.txt")) }));
        assert_eq!(res["status"], "error", "{res}");
        let res = post_rpc(port, "workspaces.list", serde_json::json!({}));
        assert!(!res.to_string().contains("nope"));

        // Unless asked to create it.
        let res = post_rpc(port, "workspaces.add", serde_json::json!({ "path": path(&missing), "create": true }));
        assert_eq!(res["status"], "success", "{res}");
        assert!(missing.is_dir());
        post_rpc(port, "workspaces.remove", serde_json::json!({ "path": path(&missing) }));

        let _ = fs::remove_dir_all(&root);
    }


    // --- WebSocket streaming ---

    /// A bare-bones WebSocket client, enough to exercise the server's framing.
    struct TestWs {
        stream: TcpStream,
    }

    impl TestWs {
        fn connect(port: u16, path: &str) -> TestWs {
            Self::connect_with(port, path, &[])
        }

        fn connect_with(port: u16, path: &str, headers: &[&str]) -> TestWs {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let extra: String = headers.iter().map(|h| format!("{h}\r\n")).collect();
            let request = format!(
                "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
                path, port, extra
            );
            stream.write_all(request.as_bytes()).unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            assert!(head.starts_with("HTTP/1.1 101"), "handshake failed: {head}");
            assert!(head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "bad accept key: {head}");
            TestWs { stream }
        }

        fn send(&mut self, opcode: u8, payload: &[u8]) {
            let mask = [0x12u8, 0x34, 0x56, 0x78];
            let mut frame = vec![0x80 | opcode];
            let len = payload.len();
            if len < 126 {
                frame.push(0x80 | len as u8);
            } else {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            frame.extend_from_slice(&mask);
            frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
            self.stream.write_all(&frame).unwrap();
        }

        fn send_json(&mut self, value: Value) {
            self.send(0x1, value.to_string().as_bytes());
        }

        fn send_input(&mut self, input: &str) {
            self.send(0x2, input.as_bytes());
        }

        fn recv(&mut self) -> (u8, Vec<u8>) {
            let mut head = [0u8; 2];
            self.stream.read_exact(&mut head).expect("timed out waiting for a frame");
            let opcode = head[0] & 0x0f;
            let mut len = (head[1] & 0x7f) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                self.stream.read_exact(&mut ext).unwrap();
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.stream.read_exact(&mut ext).unwrap();
                len = u64::from_be_bytes(ext) as usize;
            }
            let mut payload = vec![0u8; len];
            self.stream.read_exact(&mut payload).unwrap();
            (opcode, payload)
        }

        /// Next text message, skipping output frames.
        fn recv_json(&mut self) -> Value {
            loop {
                let (opcode, payload) = self.recv();
                match opcode {
                    0x1 => return serde_json::from_slice(&payload).unwrap(),
                    0x2 => continue,
                    other => panic!("expected a text message, got opcode {other}"),
                }
            }
        }

        /// Next text message of the given type.
        fn recv_type(&mut self, kind: &str) -> Value {
            loop {
                let msg = self.recv_json();
                if msg["type"] == kind {
                    return msg;
                }
            }
        }

        /// Output received until `needle` shows up, plus the bytes counted.
        fn output_until(&mut self, needle: &str) -> (String, u64) {
            let mut out = Vec::new();
            loop {
                let (opcode, payload) = self.recv();
                match opcode {
                    0x2 => {
                        out.extend_from_slice(&payload);
                        let text = String::from_utf8_lossy(&out).into_owned();
                        if text.contains(needle) {
                            return (text, out.len() as u64);
                        }
                    }
                    0x8 => panic!("closed before {needle:?}: {:?}", String::from_utf8_lossy(&out)),
                    _ => {}
                }
            }
        }

        /// Close code of the close frame that should come next (after any messages).
        fn close_code(&mut self) -> u16 {
            loop {
                let (opcode, payload) = self.recv();
                if opcode == 0x8 {
                    return u16::from_be_bytes([payload[0], payload[1]]);
                }
            }
        }
    }

    fn spawn_sh(port: u16, cols: u64, rows: u64) -> String {
        let res = post_rpc(port, "pty.spawn", serde_json::json!({ "command": ["/bin/sh"], "cols": cols, "rows": rows }));
        res["result"]["pty_id"].as_str().unwrap().to_string()
    }

    fn session_size(port: u16, pty_id: &str) -> (u64, u64) {
        let list = post_rpc(port, "pty.list", serde_json::json!({}));
        let entry = list["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["pty_id"] == pty_id)
            .cloned()
            .expect("session listed");
        (entry["cols"].as_u64().unwrap(), entry["rows"].as_u64().unwrap())
    }

    fn wait_for_size(port: u16, pty_id: &str, expected: (u64, u64)) {
        for _ in 0..100 {
            if session_size(port, pty_id) == expected {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("size never became {:?}; is {:?}", expected, session_size(port, pty_id));
    }

    #[cfg(unix)]
    #[test]
    fn test_every_viewer_gets_the_whole_stream() {
        let port = spawn_test_server();
        let pty_id = spawn_sh(port, 80, 24);

        let mut a = TestWs::connect(port, &format!("/ws?pty_id={pty_id}"));
        let mut b = TestWs::connect(port, &format!("/ws?pty_id={pty_id}"));
        assert_eq!(a.recv_json()["type"], "hello");
        assert_eq!(b.recv_json()["type"], "hello");

        // The shell computes the marker, so the echoed command line doesn't match it.
        a.send_input("echo multi-$((40+2))\n");
        a.output_until("multi-42");
        b.output_until("multi-42");

        // The old drain-style RPC still sees it too: nobody takes output from anyone.
        let read = post_rpc(port, "pty.read", serde_json::json!({ "pty_id": pty_id }));
        assert!(read["result"]["output"].as_str().unwrap().contains("multi-42"));

        // A viewer that joins later gets the history replayed.
        let mut late = TestWs::connect(port, &format!("/ws?pty_id={pty_id}"));
        let hello = late.recv_json();
        assert_eq!(hello["reset"], true);
        assert_eq!(hello["offset"], 0);
        late.output_until("multi-42");

        post_rpc(port, "pty.close", serde_json::json!({ "pty_id": pty_id }));
    }

    #[cfg(unix)]
    #[test]
    fn test_reconnect_resumes_from_offset_without_repeats() {
        let port = spawn_test_server();
        let pty_id = spawn_sh(port, 80, 24);

        let mut first = TestWs::connect(port, &format!("/ws?pty_id={pty_id}"));
        let hello = first.recv_json();
        let start = hello["offset"].as_u64().unwrap();
        first.send_input("echo first-$((1+1))\n");
        let (_, received) = first.output_until("first-2");
        let offset = start + received;
        drop(first);

        // Output produced while nobody is connected.
        post_rpc(port, "pty.write", serde_json::json!({ "pty_id": pty_id, "input": "echo second-$((2+2))\n" }));

        let mut resumed = TestWs::connect(port, &format!("/ws?pty_id={pty_id}&since={offset}"));
        let hello = resumed.recv_json();
        assert_eq!(hello["reset"], false);
        assert_eq!(hello["offset"].as_u64().unwrap(), offset);
        let (text, _) = resumed.output_until("second-4");
        assert!(!text.contains("first-2"), "output before the offset was repeated: {text:?}");

        // An offset the server never produced (e.g. from before a restart) starts over.
        let mut stale = TestWs::connect(port, &format!("/ws?pty_id={pty_id}&since=999999999"));
        let hello = stale.recv_json();
        assert_eq!(hello["reset"], true);
        assert_eq!(hello["offset"], 0);

        post_rpc(port, "pty.close", serde_json::json!({ "pty_id": pty_id }));
    }

    #[cfg(unix)]
    #[test]
    fn test_new_viewer_gets_recent_output_and_older_output_on_request() {
        let port = spawn_test_server();
        let pty_id = spawn_sh(port, 80, 24);
        let mut first = TestWs::connect(port, &format!("/ws?pty_id={pty_id}"));
        assert!(first.recv_json()["replay_to"].is_null(), "the first viewer answers queries");
        first.send_input("seq 1 60000; echo all-$((1+1))\n");
        let (_, end) = first.output_until("all-2");
        assert!(end > 2 * sessions::REPLAY_BYTES as u64);

        let held = |query: &str| {
            let hello = TestWs::connect(port, &format!("/ws?pty_id={pty_id}{query}")).recv_json();
            assert_eq!(hello["reset"], true);
            assert_eq!(hello["history_start"], 0);
            hello["replay_to"].as_u64().unwrap() - hello["offset"].as_u64().unwrap()
        };
        let recent = held("");
        assert!(recent <= sessions::REPLAY_BYTES as u64);
        let more = held(&format!("&replay={}", 2 * sessions::REPLAY_BYTES));
        assert!(more > recent && more <= 2 * sessions::REPLAY_BYTES as u64);
        assert!(held("&replay=99999999") >= end, "everything kept can be requested");
        // A viewer too far behind starts over from the recent output.
        assert!(held("&since=0") <= sessions::REPLAY_BYTES as u64);

        post_rpc(port, "pty.close", serde_json::json!({ "pty_id": pty_id }));
    }

    #[cfg(unix)]
    #[test]
    fn test_size_follows_the_viewer_that_last_typed_or_focused() {
        let port = spawn_test_server();
        let pty_id = spawn_sh(port, 80, 24);
        let mut desk = TestWs::connect(port, &format!("/ws?pty_id={pty_id}"));
        let mut phone = TestWs::connect(port, &format!("/ws?pty_id={pty_id}"));
        desk.recv_json();
        phone.recv_json();

        desk.send_json(serde_json::json!({ "type": "resize", "cols": 120, "rows": 40, "claim": true }));
        wait_for_size(port, &pty_id, (120, 40));

        // A viewer that isn't in use doesn't take the size away.
        phone.send_json(serde_json::json!({ "type": "resize", "cols": 45, "rows": 20, "claim": false }));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(session_size(port, &pty_id), (120, 40));

        // Focusing (or typing) does, and every viewer is told the new size.
        phone.send_json(serde_json::json!({ "type": "focus" }));
        wait_for_size(port, &pty_id, (45, 20));
        loop {
            let state = desk.recv_type("state");
            if (state["cols"].as_u64(), state["rows"].as_u64()) == (Some(45), Some(20)) {
                break;
            }
        }

        desk.send_input(" ");
        wait_for_size(port, &pty_id, (120, 40));

        // The desktop app's RPC resize holds until a web viewer is used again.
        post_rpc(port, "pty.resize", serde_json::json!({ "pty_id": pty_id, "cols": 90, "rows": 30 }));
        wait_for_size(port, &pty_id, (90, 30));
        phone.send_json(serde_json::json!({ "type": "resize", "cols": 46, "rows": 21, "claim": false }));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(session_size(port, &pty_id), (90, 30));

        post_rpc(port, "pty.close", serde_json::json!({ "pty_id": pty_id }));
    }

    #[test]
    fn test_unknown_session_is_reported_and_closed() {
        let port = spawn_test_server();
        let mut ws = TestWs::connect(port, "/ws?pty_id=nope-1");
        let msg = ws.recv_json();
        assert_eq!(msg["code"], "not_found");
        assert_eq!(ws.close_code(), sessions::CLOSE_NOT_FOUND);
    }

    #[cfg(unix)]
    #[test]
    fn test_close_and_exit_reach_viewers_and_the_event_feed() {
        let port = spawn_test_server();
        let mut events = TestWs::connect(port, "/events");
        assert_eq!(events.recv_json()["type"], "sessions");

        let pty_id = spawn_sh(port, 80, 24);
        let listed = |msg: &Value, id: &str| {
            msg["sessions"].as_array().unwrap().iter().any(|s| s["pty_id"] == id)
        };
        loop {
            let msg = events.recv_type("sessions");
            if listed(&msg, &pty_id) {
                break;
            }
        }

        let mut viewer = TestWs::connect(port, &format!("/ws?pty_id={pty_id}"));
        viewer.recv_json();
        post_rpc(port, "pty.close", serde_json::json!({ "pty_id": pty_id }));
        assert_eq!(viewer.close_code(), sessions::CLOSE_TERMINATED);
        loop {
            let msg = events.recv_type("sessions");
            if !listed(&msg, &pty_id) {
                break;
            }
        }

        // A program that ends on its own: its output is still delivered, then `exit`.
        let res = post_rpc(port, "pty.spawn", serde_json::json!({ "command": ["/bin/sh", "-c", "printf done-$((3+4))"] }));
        let exiting = res["result"]["pty_id"].as_str().unwrap().to_string();
        let mut viewer = TestWs::connect(port, &format!("/ws?pty_id={exiting}"));
        viewer.recv_json();
        viewer.output_until("done-7");
        assert_eq!(viewer.recv_type("exit")["type"], "exit");
        assert_eq!(viewer.close_code(), sessions::CLOSE_EXITED);
    }

    // --- Auth & notifications ---

    /// A raw HTTP request; returns the status code and body.
    fn http(port: u16, method: &str, path: &str, headers: &[&str], body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let extra: String = headers.iter().map(|h| format!("{h}\r\n")).collect();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let response = String::from_utf8_lossy(&raw).into_owned();
        let code = response.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = response.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
        (code, body)
    }

    fn rpc_body(method: &str) -> String {
        serde_json::json!({ "method": method, "params": {} }).to_string()
    }

    #[test]
    fn test_auth_guards_api_and_sockets_but_not_the_app_shell() {
        let (port, _state) = spawn_test_server_with(true);

        // The page, its service worker and manifest load without a login.
        for path in ["/", "/sw.js", "/manifest.webmanifest", "/icon-192.png"] {
            assert_eq!(http(port, "GET", path, &[], "").0, 200, "{path}");
        }
        let (code, body) = http(port, "GET", "/auth/status", &[], "");
        assert_eq!(code, 200);
        let status: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(status["enabled"], true);
        assert_eq!(status["authenticated"], false);

        assert_eq!(http(port, "POST", "/api", &[], &rpc_body("pty.list")).0, 401);
        assert_eq!(http(port, "POST", "/push/config", &[], "{}").0, 401);
        assert_eq!(http(port, "POST", "/api", &["Authorization: Bearer wrong"], &rpc_body("pty.list")).0, 401);
        assert_eq!(http(port, "POST", "/api", &["Authorization: Bearer test-key"], &rpc_body("pty.list")).0, 200);

        let mut ws = TestWs::connect(port, "/events");
        assert_eq!(ws.recv_json()["code"], "unauthorized");
        assert_eq!(ws.close_code(), CLOSE_UNAUTHORIZED);

        // Logging in with the key gives a cookie that opens the API.
        let origin = format!("Origin: http://127.0.0.1:{port}");
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let body = r#"{"key":"test-key"}"#;
        write!(
            stream,
            "POST /auth/login HTTP/1.1\r\nHost: x\r\n{origin}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let cookie = response
            .lines()
            .find_map(|l| l.strip_prefix("Set-Cookie: "))
            .and_then(|c| c.split(';').next())
            .expect("session cookie")
            .to_string();
        let cookie_header = format!("Cookie: {cookie}");
        assert_eq!(http(port, "POST", "/api", &[&cookie_header, &origin], &rpc_body("pty.list")).0, 200);
        let (code, body) = http(port, "POST", "/push/config", &[&cookie_header, &origin], "{}");
        assert_eq!(code, 200);
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["public_key"].as_str().unwrap().len(), 87);
    }

    #[cfg(unix)]
    #[test]
    fn test_agent_hooks_raise_notifications_on_the_event_feed() {
        let (port, state) = spawn_test_server_with(true);
        let bearer = "Authorization: Bearer test-key";
        let (_, body) = http(port, "POST", "/api", &[bearer], &serde_json::json!({ "method": "pty.spawn", "params": { "command": ["/bin/sh"] } }).to_string());
        let pty_id = serde_json::from_str::<Value>(&body).unwrap()["result"]["pty_id"].as_str().unwrap().to_string();
        let token = state.session(&pty_id).unwrap().hook_token.clone();

        // The hook URL reaches programs in the terminal.
        let (_, body) = http(port, "POST", "/api", &[bearer], &serde_json::json!({ "method": "pty.write", "params": { "pty_id": pty_id, "input": "echo \"url=$GHOST_MUX_HOOK_URL\"\n" } }).to_string());
        assert!(body.contains("success"));
        let expected = format!("url=http://127.0.0.1:{port}/hook/{pty_id}/{token}");
        let mut found = false;
        for _ in 0..50 {
            let (_, out) = http(port, "POST", "/api", &[bearer], &serde_json::json!({ "method": "pty.read", "params": { "pty_id": pty_id, "since": 0 } }).to_string());
            if serde_json::from_str::<Value>(&out).unwrap()["result"]["output"].as_str().unwrap_or("").contains(&expected) {
                found = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(found, "GHOST_MUX_HOOK_URL not visible in the terminal");

        let mut events = TestWs::connect_with(port, "/events", &[bearer]);
        events.recv_type("sessions");

        // Without the session's token, hooks are refused when auth is on.
        assert_eq!(http(port, "POST", &format!("/hook/{pty_id}/Stop"), &[], "").0, 403);
        assert_eq!(http(port, "POST", &format!("/hook/{pty_id}/nottoken/Stop"), &[], "").0, 403);

        let hook = |event: &str| http(port, "POST", &format!("/hook/{pty_id}/{token}/{event}"), &[], "").0;
        // A session that starts and ends without a turn is not news; a turn is.
        assert_eq!(hook("UserPromptSubmit"), 200);
        assert_eq!(hook("PostToolUse"), 200);
        assert_eq!(hook("PermissionRequest"), 200);
        let note = events.recv_type("notify");
        assert_eq!(note["kind"], "needs_input");
        assert_eq!(note["pty_id"], pty_id.as_str());
        assert!(note["title"].as_str().unwrap().ends_with("needs your input"));
        // The same alert again right away is dropped; finishing the turn is not.
        assert_eq!(hook("PermissionRequest"), 200);
        assert_eq!(hook("Stop"), 200);
        let note = events.recv_type("notify");
        assert_eq!(note["kind"], "finished", "duplicate needs_input was not debounced: {note}");
        // Ending the session right after the turn doesn't notify again.
        assert_eq!(hook("SessionEnd"), 200);
        assert_eq!(hook("Start"), 200);
        assert_eq!(hook("Stop"), 200);
        assert_eq!(events.recv_type("notify")["kind"], "finished");

        http(port, "POST", "/api", &[bearer], &serde_json::json!({ "method": "pty.close", "params": { "pty_id": pty_id } }).to_string());
    }


    // --- Agent chats (fake agents speaking each protocol) ---

    /// Starts a test server whose `agent` is replaced by a shell script.
    #[cfg(unix)]
    fn chat_server(agent: &'static str, script: &str) -> (u16, PathBuf) {
        let (port, dir, _) = chat_server_with(agent, script);
        (port, dir)
    }

    #[cfg(unix)]
    fn write_script(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn chat_server_with(agent: &'static str, script: &str) -> (u16, PathBuf, Arc<ServerState>) {
        use std::os::unix::fs::PermissionsExt;
        let (port, state) = spawn_test_server_with(false);
        let dir = std::env::temp_dir().join(format!("ghost_mux_chat_{}_{}", std::process::id(), port));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("fake-{agent}.sh"));
        fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        state.agent_commands.lock().unwrap().insert(agent.to_string(), vec![path.to_string_lossy().to_string()]);
        // The agent's own UI: prints how it was started and where hooks go, then
        // waits like a TUI until Ctrl-C.
        let tui = dir.join(format!("fake-{agent}-tui.sh"));
        write_script(&tui, "echo \"TUI $*\"\necho \"HOOK=$GHOST_MUX_HOOK_URL\"\nexec cat\n");
        state.agent_commands.lock().unwrap().insert(format!("{agent}:terminal"), vec![tui.to_string_lossy().to_string()]);
        let _ = fs::Permissions::from_mode(0o755);
        (port, dir, state)
    }

    fn pty_output(port: u16, pty_id: &str, needle: &str) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let res = post_rpc(port, "pty.read", serde_json::json!({ "pty_id": pty_id, "since": 0 }));
            let out = res["result"]["output"].as_str().unwrap_or("").to_string();
            if out.contains(needle) {
                return out;
            }
            assert!(std::time::Instant::now() < deadline, "no {needle:?} in {out:?}");
            thread::sleep(Duration::from_millis(30));
        }
    }

    fn chat_state(port: u16, chat_id: &str) -> Value {
        post_rpc(port, "chat.read", serde_json::json!({ "chat_id": chat_id, "since": 0 }))["result"]["state"].clone()
    }

    fn start_chat(port: u16, agent: &str, cwd: &Path) -> String {
        let res = post_rpc(port, "chat.start", serde_json::json!({ "agent": agent, "cwd": cwd.to_string_lossy() }));
        assert_eq!(res["status"], "success", "{res}");
        res["result"]["chat_id"].as_str().unwrap().to_string()
    }

    /// Polls `chat.read` until `done` holds for the whole log.
    fn chat_events_until(port: u16, chat_id: &str, done: impl Fn(&[Value]) -> bool) -> (Vec<Value>, Value) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let res = post_rpc(port, "chat.read", serde_json::json!({ "chat_id": chat_id, "since": 0 }));
            let events = res["result"]["events"].as_array().cloned().unwrap_or_default();
            if done(&events) {
                return (events, res["result"]["state"].clone());
            }
            assert!(std::time::Instant::now() < deadline, "timed out; events so far: {events:#?}");
            thread::sleep(Duration::from_millis(30));
        }
    }

    fn has(events: &[Value], kind: &str) -> bool {
        events.iter().any(|e| e["type"] == kind)
    }

    fn joined_text(events: &[Value]) -> String {
        events.iter().filter(|e| e["type"] == "text").map(|e| e["delta"].as_str().unwrap()).collect()
    }

    fn tool_state(events: &[Value], id: &str) -> Value {
        let mut merged = serde_json::json!({});
        for e in events.iter().filter(|e| e["type"] == "tool" && e["id"] == id) {
            for (k, v) in e.as_object().unwrap() {
                merged[k] = v.clone();
            }
        }
        merged
    }

    #[cfg(unix)]
    const FAKE_CLAUDE: &str = r#"
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*) echo '{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}' ;;
    *'"type":"user"'*)
      echo '{"type":"system","subtype":"init","session_id":"sess-1","model":"fake-model","permissionMode":"default"}'
      echo '{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}},"parent_tool_use_id":null}'
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}},"parent_tool_use_id":null}'
      echo '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}},"parent_tool_use_id":null}'
      echo '{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Hello"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo hi"}}]},"parent_tool_use_id":null}'
      echo '{"type":"control_request","request_id":"perm-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"echo hi"},"permission_suggestions":[]}}'
      ;;
    *'"behavior":"allow"'*)
      echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"hi","is_error":false}]},"parent_tool_use_id":null}'
      echo '{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","total_cost_usd":0.01,"duration_ms":5}'
      ;;
  esac
done
"#;

    #[test]
    #[cfg(unix)]
    fn test_claude_chat_streams_asks_and_resumes() {
        let (port, dir) = chat_server("claude", FAKE_CLAUDE);
        let mut feed = TestWs::connect(port, "/events");
        let chat_id = start_chat(port, "claude", &dir);
        let mut listed = feed.recv_type("sessions");
        while !listed["chats"].to_string().contains(&chat_id) {
            listed = feed.recv_type("sessions");
        }

        let mut ws = TestWs::connect(port, &format!("/chat?chat_id={chat_id}"));
        let hello = ws.recv_type("hello");
        assert_eq!(hello["reset"], true);
        assert_eq!(hello["state"]["agent"], "claude");

        ws.send_json(serde_json::json!({ "type": "prompt", "text": "Say hello\nplease" }));
        let mut seen: Vec<Value> = Vec::new();
        while !has(&seen, "permission") {
            let msg = ws.recv_json();
            if msg["type"] == "events" {
                seen.extend(msg["events"].as_array().unwrap().iter().cloned());
            }
        }
        let ask = seen.iter().find(|e| e["type"] == "permission").unwrap().clone();
        assert_eq!(ask["id"], "perm-1");
        assert_eq!(ask["title"], "echo hi");
        assert_eq!(feed.recv_type("notify")["chat_id"], chat_id.as_str());

        ws.send_json(serde_json::json!({ "type": "answer", "id": "perm-1", "option": "allow" }));
        let (events, state) = chat_events_until(port, &chat_id, |e| has(e, "turn_end"));
        assert_eq!(events[0]["type"], "user");
        // Streamed text is not repeated when the whole message arrives.
        assert_eq!(joined_text(&events), "Hello");
        let tool = tool_state(&events, "t1");
        assert_eq!((tool["name"].as_str(), tool["status"].as_str(), tool["output"].as_str()), (Some("Bash"), Some("done"), Some("hi")));
        assert!(events.iter().any(|e| e["type"] == "permission_done" && e["choice"] == "Allow"));
        assert_eq!(state["status"], "idle");
        assert_eq!(state["model"], "fake-model");
        assert_eq!(state["agent_session"], "sess-1");
        assert_eq!(state["title"], "Say hello");
        let done = feed.recv_type("notify");
        assert_eq!((done["kind"].as_str(), done["body"].as_str()), (Some("finished"), Some("Hello")), "{done}");

        // Resuming from the end replays nothing; from the start, everything.
        let next = events.len() as u64;
        let mut resumed = TestWs::connect(port, &format!("/chat?chat_id={chat_id}&since={next}"));
        assert_eq!(resumed.recv_type("hello")["reset"], false);
        let mut fresh = TestWs::connect(port, &format!("/chat?chat_id={chat_id}"));
        assert_eq!(fresh.recv_type("hello")["reset"], true);
        assert_eq!(fresh.recv_type("events")["events"].as_array().unwrap().len(), events.len());

        // Answering twice is refused; closing ends every viewer.
        let res = post_rpc(port, "chat.answer", serde_json::json!({ "chat_id": chat_id, "request_id": "perm-1", "option": "allow" }));
        assert_eq!(res["status"], "error");
        post_rpc(port, "chat.close", serde_json::json!({ "chat_id": chat_id }));
        assert_eq!(ws.close_code(), sessions::CLOSE_TERMINATED);
        let mut gone = TestWs::connect(port, &format!("/chat?chat_id={chat_id}"));
        assert_eq!(gone.close_code(), sessions::CLOSE_NOT_FOUND);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn test_antigravity_chat_over_acp() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}' ;;
    *'"method":"session/new"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s-1","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"auto","name":"Auto"}]},"models":{"currentModelId":"g","availableModels":[{"modelId":"g","name":"Gem"}]}}}' ;;
    *'"method":"session/prompt"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"tool_call","toolCallId":"c1","name":"run_command","title":"echo hi","kind":"execute","status":"pending","rawInput":{"CommandLine":"echo hi"}}}}'
      echo '{"jsonrpc":"2.0","id":"p1","method":"session/request_permission","params":{"sessionId":"s-1","toolCall":{"toolCallId":"c1","title":"echo hi"},"options":[{"optionId":"ok","name":"Allow","kind":"allow_once"},{"optionId":"no","name":"Reject","kind":"reject_once"}]}}'
      echo '{"jsonrpc":"2.0","id":9,"method":"fs/read_text_file","params":{}}' ;;
    *'"optionId":"ok"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"hi"}}]}}}'
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done"},"messageId":"a"}}}'
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"session_info_update","title":"Echo test"}}}'
      echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}' ;;
    *'"error"'*'"id":9'*|*'"id":9'*'"error"'*) echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"refused ok"}}}}' ;;
  esac
done
"#;
        let (port, dir) = chat_server("agy", script);
        let chat_id = start_chat(port, "antigravity", &dir);
        // Sent before the session exists: queued until it does.
        post_rpc(port, "chat.send", serde_json::json!({ "chat_id": chat_id, "text": "run echo" }));
        let (events, state) = chat_events_until(port, &chat_id, |e| has(e, "permission"));
        assert_eq!(state["status"], "waiting");
        assert_eq!(state["mode"], "default");
        assert_eq!(state["model"], "Gem");
        let ask = events.iter().find(|e| e["type"] == "permission").unwrap();
        assert_eq!(ask["id"], "acp-p1");
        assert_eq!(ask["options"][1]["label"], "Reject");

        let res = post_rpc(port, "chat.answer", serde_json::json!({ "chat_id": chat_id, "request_id": "acp-p1", "option": "ok" }));
        assert_eq!(res["status"], "success", "{res}");
        let (events, state) = chat_events_until(port, &chat_id, |e| has(e, "turn_end") && has(e, "thinking"));
        assert_eq!(joined_text(&events), "Done");
        let tool = tool_state(&events, "c1");
        assert_eq!((tool["status"].as_str(), tool["output"].as_str(), tool["title"].as_str()), (Some("done"), Some("hi"), Some("echo hi")));
        assert_eq!(state["status"], "idle");
        assert_eq!(state["title"], "Echo test");

        let res = post_rpc(port, "chat.set_mode", serde_json::json!({ "chat_id": chat_id, "mode": "auto" }));
        assert_eq!(res["status"], "success", "{res}");
        let res = post_rpc(port, "chat.set_mode", serde_json::json!({ "chat_id": chat_id, "mode": "yolo" }));
        assert_eq!(res["status"], "error");
        post_rpc(port, "chat.close", serde_json::json!({ "chat_id": chat_id }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn test_pi_chat_over_rpc_mode() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"get_state"'*) echo '{"id":"state","type":"response","command":"get_state","success":true,"data":{"model":{"name":"Fake Pi"},"sessionId":"pi-1"}}' ;;
    *'"type":"prompt"'*)
      echo '{"type":"agent_start"}'
      echo '{"type":"message_start","message":{"role":"assistant"}}'
      echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Yo"}}'
      echo '{"type":"extension_ui_request","id":"d1","method":"confirm","title":"Proceed?","message":"Really?"}' ;;
    *'"confirmed":true'*)
      echo '{"type":"tool_execution_start","toolCallId":"x1","toolName":"bash","args":{"command":"ls"}}'
      echo '{"type":"tool_execution_end","toolCallId":"x1","toolName":"bash","result":{"content":[{"type":"text","text":"file"}]},"isError":true}'
      echo '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"402: no credits"}}'
      echo '{"type":"agent_settled"}' ;;
  esac
done
"#;
        let (port, dir) = chat_server("pi", script);
        let chat_id = start_chat(port, "pi", &dir);
        post_rpc(port, "chat.send", serde_json::json!({ "chat_id": chat_id, "text": "go" }));
        let (_, state) = chat_events_until(port, &chat_id, |e| has(e, "permission"));
        assert_eq!(state["model"], "Fake Pi");
        assert_eq!(state["status"], "waiting");
        post_rpc(port, "chat.answer", serde_json::json!({ "chat_id": chat_id, "request_id": "pi-d1", "option": "yes" }));
        let (events, state) = chat_events_until(port, &chat_id, |e| has(e, "turn_end"));
        assert_eq!(joined_text(&events), "Yo");
        assert_eq!(tool_state(&events, "x1")["status"], "error");
        assert!(events.iter().any(|e| e["type"] == "error" && e["message"] == "402: no credits"));
        assert_eq!(state["status"], "idle");
        post_rpc(port, "chat.close", serde_json::json!({ "chat_id": chat_id }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn test_chat_reports_an_agent_that_dies() {
        let (port, dir) = chat_server("claude", "echo 'Not logged in. Run claude login.' >&2\nexit 3\n");
        let chat_id = start_chat(port, "claude", &dir);
        let (events, state) = chat_events_until(port, &chat_id, |e| has(e, "exit"));
        let exit = events.iter().find(|e| e["type"] == "exit").unwrap();
        assert_eq!(exit["code"], 3);
        assert!(exit["message"].as_str().unwrap().contains("Not logged in"), "{exit}");
        assert_eq!(state["status"], "exited");
        let res = post_rpc(port, "chat.send", serde_json::json!({ "chat_id": chat_id, "text": "hi" }));
        assert_eq!(res["status"], "error");

        let res = post_rpc(port, "chat.start", serde_json::json!({ "agent": "vim", "cwd": dir.to_string_lossy() }));
        assert_eq!(res["status"], "error");
        let res = post_rpc(port, "chat.start", serde_json::json!({ "agent": "claude", "cwd": dir.join("missing").to_string_lossy() }));
        assert_eq!(res["status"], "error");
        let listed = post_rpc(port, "chat.list", serde_json::json!({}));
        assert_eq!(listed["result"]["chats"].as_array().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn test_claude_chat_hands_over_to_the_terminal_and_back() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*) echo '{"type":"control_response","response":{"subtype":"success","request_id":"init","response":{}}}' ;;
    *'"subtype":"interrupt"'*) echo '{"type":"result","subtype":"error_during_execution","is_error":true}' ;;
    *hang*) ;;
    *'"type":"user"'*)
      echo '{"type":"assistant","message":{"id":"m-'$$'","content":[{"type":"text","text":"pong"}]},"parent_tool_use_id":null}'
      echo '{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn"}' ;;
  esac
done
"#;
        let (port, dir, state) = chat_server_with("claude", script);
        let sessions = dir.join("sessions");
        *state.chat_sessions_root.lock().unwrap() = Some(sessions.clone());
        let chat_id = start_chat(port, "claude", &dir);
        let session = chat_state(port, &chat_id)["agent_session"].as_str().unwrap().to_string();
        assert_eq!(session.len(), 36, "a session id is chosen up front: {session}");
        let transcript = sessions.join("-tmp-project").join(format!("{session}.jsonl"));
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"made in the chat\"}}\n").unwrap();

        // Busy: refused unless forced, which stops the turn first.
        post_rpc(port, "chat.send", serde_json::json!({ "chat_id": chat_id, "text": "hang on" }));
        let res = post_rpc(port, "chat.switch", serde_json::json!({ "chat_id": chat_id, "to": "terminal" }));
        assert!(res["error"].as_str().unwrap_or("").starts_with("busy"), "{res}");
        let res = post_rpc(port, "chat.switch", serde_json::json!({ "chat_id": chat_id, "to": "terminal", "force": true }));
        assert_eq!(res["status"], "success", "{res}");
        let pty_id = res["result"]["pty_id"].as_str().unwrap().to_string();
        let (events, _) = chat_events_until(port, &chat_id, |e| has(e, "turn_end"));
        let end = events.iter().find(|e| e["type"] == "turn_end").unwrap();
        assert_eq!((end["stop"].as_str(), end.get("error")), (Some("interrupted"), None), "stopped, not failed: {end}");

        // The agent's own UI continues the same session, in the chat's folder.
        let out = pty_output(port, &pty_id, "HOOK=");
        assert!(out.contains(&format!("TUI --resume {session}")), "{out}");
        let st = chat_state(port, &chat_id);
        assert_eq!((st["view"].as_str(), st["status"].as_str(), st["pty_id"].as_str()), (Some("terminal"), Some("terminal"), Some(pty_id.as_str())));
        let res = post_rpc(port, "chat.send", serde_json::json!({ "chat_id": chat_id, "text": "hello?" }));
        assert_eq!(res["status"], "error");

        // Hooks from that terminal notify as the chat.
        let hook = out.lines().find_map(|l| l.trim().strip_prefix("HOOK=")).unwrap().trim().to_string();
        let hook_path = hook.splitn(4, '/').nth(3).map(|p| format!("/{p}")).unwrap();
        let mut feed = TestWs::connect(port, "/events");
        assert_eq!(http(port, "POST", &format!("{hook_path}/Start"), &[], "").0, 200);
        assert_eq!(http(port, "POST", &format!("{hook_path}/Stop"), &[], "").0, 200);
        let note = feed.recv_type("notify");
        assert_eq!(note["chat_id"], chat_id.as_str(), "{note}");
        assert!(note.get("pty_id").is_none());

        // Turns made in the terminal land in its transcript...
        let mut file = fs::OpenOptions::new().append(true).open(&transcript).unwrap();
        writeln!(file, "{}", serde_json::json!({ "type": "user", "message": { "role": "user", "content": "fix it in the tui" } })).unwrap();
        writeln!(file, "{}", serde_json::json!({ "type": "user", "isMeta": true, "message": { "role": "user", "content": "meta" } })).unwrap();
        writeln!(file, "{}", serde_json::json!({ "type": "assistant", "message": { "id": "t1", "content": [{ "type": "tool_use", "id": "tu1", "name": "Bash", "input": { "command": "make fix" } }] } })).unwrap();
        writeln!(file, "{}", serde_json::json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "tu1", "content": "fixed!" }] } })).unwrap();
        writeln!(file, "{}", serde_json::json!({ "type": "assistant", "message": { "id": "t2", "content": [{ "type": "text", "text": "All fixed" }] } })).unwrap();
        writeln!(file, "{}", serde_json::json!({ "type": "assistant", "message": { "id": "t3", "model": "<synthetic>", "content": [{ "type": "text", "text": "No response requested." }] } })).unwrap();
        writeln!(file, "{}", serde_json::json!({ "type": "summary", "summary": "x" })).unwrap();
        drop(file);

        // An agent that has just opened (again) is idle, so leaving needs no force...
        assert_eq!(http(port, "POST", &format!("{hook_path}/SessionStart"), &[], "").0, 200);
        // ...and come back with it.
        let res = post_rpc(port, "chat.switch", serde_json::json!({ "chat_id": chat_id, "to": "chat" }));
        assert_eq!(res["status"], "success", "{res}");
        assert!(post_rpc(port, "pty.list", serde_json::json!({}))["result"]["sessions"].as_array().unwrap().is_empty(), "the terminal is closed");
        let (events, st) = chat_events_until(port, &chat_id, |e| e.iter().any(|x| x["marker"] == "chat"));
        assert_eq!(st["view"], "chat");
        let imported: Vec<&Value> = events.iter().filter(|e| e["via"] == "terminal").collect();
        assert!(!events.iter().any(|e| e["text"] == "made in the chat" || e["text"] == "meta"), "only new turns: {events:#?}");
        assert!(imported.iter().any(|e| e["type"] == "user" && e["text"] == "fix it in the tui"), "{imported:#?}");
        assert!(imported.iter().any(|e| e["type"] == "text" && e["delta"] == "All fixed"));
        assert!(!imported.iter().any(|e| e["delta"] == "No response requested."));
        assert_eq!(tool_state(&events, "tu1")["output"], "fixed!");

        // The chat carries on with a new protocol process.
        post_rpc(port, "chat.send", serde_json::json!({ "chat_id": chat_id, "text": "ping" }));
        let (events, st) = chat_events_until(port, &chat_id, |e| e.iter().filter(|x| x["type"] == "turn_end").count() >= 2);
        assert_eq!(joined_text(&events[events.len() - 3..]), "pong");
        assert_eq!(st["status"], "idle");
        assert!(!has(&events, "exit"), "handing over is not exiting: {events:#?}");

        post_rpc(port, "chat.close", serde_json::json!({ "chat_id": chat_id }));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn test_antigravity_chat_brings_back_only_new_terminal_turns() {
        let script = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"protocolVersion":1}}' ;;
    *'"method":"session/new"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"sessionId":"conv-1"}}' ;;
    *'"method":"session/load"'*)
      for t in 'user_message_chunk","content":{"type":"text","text":"one"' 'agent_message_chunk","content":{"type":"text","text":"first"' 'user_message_chunk","content":{"type":"text","text":"two"' 'agent_message_chunk","content":{"type":"text","text":"second"'; do
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conv-1","update":{"sessionUpdate":"'"$t"'}}}}'
      done
      echo '{"jsonrpc":"2.0","id":'$id',"result":{}}' ;;
    *'"method":"session/prompt"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"conv-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"first"}}}}'
      echo '{"jsonrpc":"2.0","id":'$id',"result":{"stopReason":"end_turn"}}' ;;
  esac
done
"#;
        let (port, dir, _) = chat_server_with("agy", script);
        let chat_id = start_chat(port, "agy", &dir);
        post_rpc(port, "chat.send", serde_json::json!({ "chat_id": chat_id, "text": "one" }));
        chat_events_until(port, &chat_id, |e| has(e, "turn_end"));

        let res = post_rpc(port, "chat.switch", serde_json::json!({ "chat_id": chat_id, "to": "terminal" }));
        assert_eq!(res["status"], "success", "{res}");
        let out = pty_output(port, res["result"]["pty_id"].as_str().unwrap(), "HOOK=");
        assert!(out.contains("TUI --conversation conv-1"), "{out}");

        let res = post_rpc(port, "chat.switch", serde_json::json!({ "chat_id": chat_id, "to": "chat" }));
        assert_eq!(res["status"], "success", "{res}");
        let (events, st) = chat_events_until(port, &chat_id, |e| e.iter().any(|x| x["delta"] == "second"));
        let users: Vec<(&str, bool)> = events
            .iter()
            .filter(|e| e["type"] == "user")
            .map(|e| (e["text"].as_str().unwrap(), e["via"] == "terminal"))
            .collect();
        assert_eq!(users, vec![("one", false), ("two", true)], "{events:#?}");
        assert_eq!(events.iter().filter(|e| e["delta"] == "first").count(), 1, "replayed turns already shown are dropped");
        assert_eq!(st["status"], "idle");
        post_rpc(port, "chat.close", serde_json::json!({ "chat_id": chat_id }));
        let _ = fs::remove_dir_all(&dir);
    }
}

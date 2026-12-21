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

#[path = "../../src/shell_process.rs"]
mod shell_process;
mod sessions;
mod ws;

use sessions::{EventBus, PtySession, SpawnOptions, HEARTBEAT};


// --- Constants ---
const DEFAULT_COLS: usize = 80;
const DEFAULT_ROWS: usize = 24;


// Normalize agent hooks events like in hook_server.rs
fn normalize_event(raw: &str) -> &'static str {
    match raw.to_lowercase().as_str() {
        "start" | "started" | "sessionstart" | "session_start" | "task_started" | "userpromptsubmit" => "Start",
        "stop" | "completed" | "sessionend" | "session_end" | "agent-turn-complete" | "task_complete" => "Stop",
        "permissionrequest" | "waiting-for-input" | "exec_approval_request" | "apply_patch_approval_request" | "request_user_input" => "PermissionRequest",
        _ => "Unknown",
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
    lsps: Mutex<HashMap<String, LspSession>>,
    next_pty_id: AtomicU64,
    next_lsp_id: std::sync::atomic::AtomicUsize,
    /// WebSocket viewer ids; 0 is reserved for the `pty.resize` RPC.
    next_viewer_id: AtomicU64,
    port: u16,
    workspaces: Mutex<WorkspacesConfig>,
    /// Random per run and part of every PTY id, so a tab saved before a restart
    /// can't attach to an unrelated new session that reused its number.
    instance: String,
    bus: Arc<EventBus>,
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
    fn new(port: u16) -> Self {
        Self {
            ptys: Mutex::new(HashMap::new()),
            lsps: Mutex::new(HashMap::new()),
            next_pty_id: AtomicU64::new(1),
            next_lsp_id: std::sync::atomic::AtomicUsize::new(1),
            next_viewer_id: AtomicU64::new(1),
            port,
            workspaces: Mutex::new(WorkspacesConfig::load()),
            instance: instance_tag(),
            bus: Arc::new(EventBus::new()),
        }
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

    fn execute_method(&self, method: &str, params: Value) -> Result<Value, String> {
        match method {
            // --- Workspace Methods ---
            "workspaces.list" => {
                let config = self.workspaces.lock().unwrap();
                Ok(serde_json::to_value(&*config).map_err(|e| e.to_string())?)
            }
            "workspaces.add" => {
                let path_str = params.get("path").and_then(|p| p.as_str()).ok_or("Missing path")?;
                let p = Path::new(path_str);
                let canonical_path = if p.is_relative() {
                    std::env::current_dir().map_err(|e| e.to_string())?.join(p)
                } else {
                    p.to_path_buf()
                };
                // Try canonicalizing if it exists
                let canonical_path = canonical_path.canonicalize().unwrap_or(canonical_path);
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

                let seq = self.next_pty_id.fetch_add(1, Ordering::SeqCst);
                let id = format!("{}-{}", self.instance, seq);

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
                cmd.env("GHOST_MUX_HOOK_URL", &format!("http://127.0.0.1:{}/hook/{}", self.port, id));
                cmd.env("GHOST_MUX_TERMINAL_ID", &id);
                cmd.env("SUPERSET_HOST_AGENT_HOOK_URL", &format!("http://127.0.0.1:{}/hook/{}", self.port, id));
                cmd.env("SUPERSET_TERMINAL_ID", &id);
                cmd.env("SUPERSET_WORKSPACE_ID", "1");
                cmd.env("SUPERSET_TAB_ID", &id);
                cmd.env("SUPERSET_PANE_ID", &id);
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
                    },
                    self.bus.clone(),
                )?;
                self.ptys.lock().unwrap().insert(id.clone(), session);
                self.bus.bump();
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

// Handles dynamic agent callbacks
fn handle_hook(path: &str, req_body: &str, server_state: &ServerState) -> Result<(), String> {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() || segments[0] != "hook" {
        return Err("Not a hook endpoint".into());
    }

    let pty_id = segments.get(1).ok_or("Missing terminal/pty id in hook path")?.to_string();
    let mut event = segments.get(2).map(|s| s.to_string());

    // Extract event type from JSON body if not present in path or as validation
    if event.is_none() && !req_body.trim().is_empty() {
        if let Ok(v) = serde_json::from_str::<Value>(req_body) {
            if let Some(ev) = v.get("eventType").and_then(|x| x.as_str()) {
                event = Some(ev.to_string());
            }
        }
    }

    let event_name = event.ok_or("Missing hook event type")?;
    let normalized = normalize_event(&event_name);

    match server_state.session(&pty_id) {
        Some(pty) => {
            pty.set_agent_event(normalized);
            Ok(())
        }
        None => Err(format!("PTY session {} not found for hook", pty_id)),
    }
}

const INDEX_HTML: &[u8] = include_bytes!("../../web/dist/index.html");
const APP_JS: &[u8] = include_bytes!("../../web/dist/app.js");
const STYLE_CSS: &[u8] = include_bytes!("../../web/dist/style.css");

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
        let response = "HTTP/1.1 200 OK\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: POST, GET, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nContent-Length: 0\r\n\r\n";
        let _ = stream.write_all(response.as_bytes());
        return;
    }

    if is_get {
        let file_path = path.split('?').next().unwrap_or("/");

        if file_path == "/ws" || file_path == "/events" {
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

            if file_path == "/events" {
                serve_events(conn, ws_reader, server_state);
                return;
            }

            let pty_id = query_param(&path, "pty_id");
            let since = query_param(&path, "since").and_then(|s| s.parse::<u64>().ok());
            match pty_id.as_deref().and_then(|id| server_state.session(id)) {
                Some(session) => {
                    let viewer = server_state.next_viewer_id.fetch_add(1, Ordering::SeqCst);
                    let instance = server_state.instance.clone();
                    sessions::serve_terminal(conn, ws_reader, session, viewer, since, &instance);
                }
                None => {
                    let _ = conn.send_text(r#"{"type":"error","code":"not_found"}"#);
                    conn.close(sessions::CLOSE_NOT_FOUND, "session not found");
                }
            }
            return;
        }

        if file_path.contains("..") {
            send_html_response(stream, 403, "Forbidden", "<h1>403 Forbidden</h1>");
            return;
        }

        let target_file = if file_path == "/" {
            "index.html"
        } else {
            file_path.strip_prefix('/').unwrap_or(file_path)
        };

        match target_file {
            "index.html" => {
                send_file_response(stream, 200, "OK", "text/html", INDEX_HTML);
            }
            "app.js" => {
                send_file_response(stream, 200, "OK", "application/javascript", APP_JS);
            }
            "style.css" => {
                send_file_response(stream, 200, "OK", "text/css", STYLE_CSS);
            }
            _ => {
                send_html_response(stream, 404, "Not Found", "<h1>404 Not Found</h1>");
            }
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

    // Check if it's an agent lifecycle hook endpoint
    if path.starts_with("/hook/") {
        match handle_hook(&path, &req_body, &server_state) {
            Ok(_) => {
                send_response(stream, 200, "OK", &serde_json::json!({ "success": true }));
            }
            Err(err) => {
                send_response(stream, 400, "Bad Request", &serde_json::json!({ "error": err }));
            }
        }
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

fn send_response(mut stream: TcpStream, status_code: u16, status_text: &str, body: &Value) {
    let body_str = match serde_json::to_string(body) {
        Ok(s) => s,
        Err(_) => "{\"status\":\"error\",\"error\":\"Serialization failure\"}".to_string(),
    };
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\n\r\n{}",
        status_code, status_text, body_str.len(), body_str
    );
    let _ = stream.write_all(response.as_bytes());
}

fn send_file_response(mut stream: TcpStream, status_code: u16, status_text: &str, mime_type: &str, content: &[u8]) {
    let response = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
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

/// Value of a request header, matched case-insensitively.
fn header_value(headers: &[String], name: &str) -> Option<String> {
    headers.iter().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
    })
}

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
    loop {
        let version = bus.version();
        let message = if seen != Some(version) {
            seen = Some(version);
            serde_json::json!({
                "type": "sessions",
                "instance": state.instance,
                "sessions": state.session_list(),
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


fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut port = 3030;
    let mut host = "127.0.0.1".to_string();

    // Command line args parser
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" | "-p" => {
                if i + 1 < args.len() {
                    if let Ok(p) = args[i + 1].parse::<u16>() {
                        port = p;
                    }
                    i += 1;
                }
            }
            "--host" | "-h" => {
                if i + 1 < args.len() {
                    host = args[i + 1].clone();
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    let listener_addr = format!("{}:{}", host, port);
    let listener = TcpListener::bind(&listener_addr).expect("Failed to bind TCP listener");
    println!("Headless IDE server running on http://{}", listener_addr);

    let state = Arc::new(ServerState::new(port));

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
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(ServerState::new(port));
        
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
        port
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


    // --- WebSocket streaming ---

    /// A bare-bones WebSocket client, enough to exercise the server's framing.
    struct TestWs {
        stream: TcpStream,
    }

    impl TestWs {
        fn connect(port: u16, path: &str) -> TestWs {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let request = format!(
                "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
                path, port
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
}

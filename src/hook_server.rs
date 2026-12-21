use std::net::TcpListener;
use std::io::{Read, Write};
use std::sync::mpsc::Sender;
use std::thread;

pub struct HookEvent {
    pub terminal_id: usize,
    pub event_type: String,
}

pub fn start_hook_server(tx: Sender<HookEvent>) -> Option<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let port = listener.local_addr().ok()?.port();
    
    thread::spawn(move || {
        for stream in listener.incoming() {
            if let Ok(mut stream) = stream {
                let mut buffer = vec![0; 8192];
                if let Ok(bytes_read) = stream.read(&mut buffer) {
                    let request = String::from_utf8_lossy(&buffer[..bytes_read]);
                    
                    let mut terminal_id = None;
                    let mut event_type = None;
                    
                    // Parse path: POST /hook/<terminal_id>/<event_type> HTTP/1.1
                    // or POST /<terminal_id>/<event_type>
                    let first_line = request.lines().next().unwrap_or("");
                    let parts: Vec<&str> = first_line.split_whitespace().collect();
                    if parts.len() >= 2 {
                        let path = parts[1];
                        let path_segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
                        
                        if path_segments.len() >= 3 && path_segments[0] == "hook" {
                            if let Ok(id) = path_segments[1].parse::<usize>() {
                                terminal_id = Some(id);
                                event_type = Some(path_segments[2].to_string());
                            }
                        } else if path_segments.len() == 2 && path_segments[0] == "hook" {
                            if let Ok(id) = path_segments[1].parse::<usize>() {
                                terminal_id = Some(id);
                            }
                        } else if path_segments.len() >= 2 {
                            if let Ok(id) = path_segments[0].parse::<usize>() {
                                terminal_id = Some(id);
                                event_type = Some(path_segments[1].to_string());
                            }
                        }
                    }
                    
                    // Fallback/Supplement from JSON body
                    if let Some(body_start) = request.find("\r\n\r\n") {
                        let body = &request[body_start + 4..];
                        if !body.trim().is_empty() {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
                                let (t_id_str, ev_str) = extract_from_json(&v);
                                if terminal_id.is_none() {
                                    if let Some(t_id) = t_id_str.and_then(|s| s.parse::<usize>().ok()) {
                                        terminal_id = Some(t_id);
                                    }
                                }
                                if event_type.is_none() {
                                    if let Some(ev) = ev_str {
                                        event_type = Some(ev);
                                    }
                                }
                            }
                        }
                    }
                    
                    if let (Some(tid), Some(ev)) = (terminal_id, event_type) {
                        let normalized = normalize_event(&ev).to_string();
                        let _ = tx.send(HookEvent {
                            terminal_id: tid,
                            event_type: normalized,
                        });
                    }
                    
                    let response = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(response.as_bytes());
                }
            }
        }
    });
    
    Some(port)
}

fn extract_from_json(v: &serde_json::Value) -> (Option<String>, Option<String>) {
    if let Some(json_obj) = v.get("json") {
        let term_id = json_obj.get("terminalId").and_then(|x| x.as_str().map(|s| s.to_string()));
        let ev_type = json_obj.get("eventType").and_then(|x| x.as_str().map(|s| s.to_string()));
        if term_id.is_some() || ev_type.is_some() {
            return (term_id, ev_type);
        }
    }
    
    let term_id = v.get("terminalId").and_then(|x| x.as_str().map(|s| s.to_string()));
    let ev_type = v.get("eventType").and_then(|x| x.as_str().map(|s| s.to_string()));
    (term_id, ev_type)
}

fn normalize_event(raw: &str) -> &'static str {
    match raw.to_lowercase().as_str() {
        "start" | "started" | "sessionstart" | "session_start" | "task_started" | "userpromptsubmit" => "Start",
        "stop" | "completed" | "sessionend" | "session_end" | "agent-turn-complete" | "task_complete" => "Stop",
        "permissionrequest" | "waiting-for-input" | "exec_approval_request" | "apply_patch_approval_request" | "request_user_input" => "PermissionRequest",
        _ => "Unknown",
    }
}

pub fn setup_agent_hooks(agents: &[crate::settings::AgentConfig]) -> anyhow::Result<()> {
    let targets: Vec<crate::agent_hooks::HookTarget> = agents
        .iter()
        .filter(|agent| agent.enabled)
        .map(|agent| crate::agent_hooks::HookTarget {
            config_file: agent.config_file.clone(),
            hook_type: agent.hook_type.clone(),
        })
        .collect();
    crate::agent_hooks::install(&targets)?;
    Ok(())
}

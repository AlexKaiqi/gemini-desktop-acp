//! Standard ACP v1 stdio JSON-RPC 2.0 server compatible with T3 Code, Zed, and JetBrains.

use crate::compat::check_compatibility;
use crate::protocol::{
    DesktopBackend, GeminiMode, TurnRequest, TurnStatus, MODEL_CHAT, MODEL_TASK,
};
use crate::session::{SessionRecord, SessionStore, StoredMessage};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use uuid::Uuid;

pub const SERVER_NAME: &str = "gemini-desktop-acp";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const WRAPPER_TAGS: &[&str] = &[
    "t3_code_instructions",
    "t3_code_orchestration_instructions",
    "runtime_info",
    "pull_request_linking",
    "workspace_folders",
];

pub fn unwrap_prompt(raw: &str) -> String {
    if let Some(start) = raw.find("<user_request>") {
        let rest = &raw[start + "<user_request>".len()..];
        if let Some(end) = rest.find("</user_request>") {
            return rest[..end].trim().to_string();
        }
    }
    let mut cleaned = raw.to_string();
    for tag in WRAPPER_TAGS {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let Some(s) = cleaned.find(&open) {
            if let Some(rel_e) = cleaned[s..].find(&close) {
                let end = s + rel_e + close.len();
                cleaned.replace_range(s..end, "");
            } else {
                break;
            }
        }
    }
    cleaned.trim().to_string()
}

pub fn extract_prompt_text(blocks: &[Value]) -> Result<String, String> {
    let mut parts = Vec::new();
    for block in blocks {
        let Some(obj) = block.as_object() else {
            continue;
        };
        let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match btype {
            "text" => {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                }
            }
            "resource_link" => {
                let uri = obj.get("uri").and_then(Value::as_str).unwrap_or("");
                if let Some(path) = uri.strip_prefix("file://") {
                    parts.push(format!("[Attached file: {path}]"));
                } else if !uri.is_empty() {
                    let name = obj.get("name").and_then(Value::as_str).unwrap_or(uri);
                    parts.push(name.to_string());
                }
            }
            "resource" => {
                if let Some(res) = obj.get("resource").and_then(Value::as_object) {
                    let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
                    let header = if uri.is_empty() {
                        "[Resource]".to_string()
                    } else {
                        format!("[Resource: {uri}]")
                    };
                    if let Some(text) = res.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            parts.push(format!("{header}\n{text}"));
                            continue;
                        }
                    }
                    if !uri.is_empty() {
                        parts.push(header);
                    }
                }
            }
            other => return Err(format!("Unsupported prompt block type: {other:?}")),
        }
    }
    Ok(unwrap_prompt(&parts.join("\n")))
}

fn make_title_hint(prompt: &str, session_id: &str) -> String {
    let first = prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let compact: String = first.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return format!("ACP {}", &session_id[..session_id.len().min(8)]);
    }
    let head: String = compact.chars().take(36).collect();
    if compact.chars().count() > 36 {
        format!("{head}…")
    } else {
        head
    }
}

pub struct AcpServer<W: Write + Send + 'static> {
    backend: Arc<dyn DesktopBackend>,
    sessions: Arc<SessionStore>,
    writer: Arc<Mutex<W>>,
    cancels: Arc<Mutex<HashMap<String, Vec<Arc<AtomicBool>>>>>,
    default_model: String,
}

impl<W: Write + Send + 'static> AcpServer<W> {
    pub fn new(
        backend: Arc<dyn DesktopBackend>,
        sessions: Arc<SessionStore>,
        writer: W,
        default_model: Option<String>,
    ) -> Self {
        Self {
            backend,
            sessions,
            writer: Arc::new(Mutex::new(writer)),
            cancels: Arc::new(Mutex::new(HashMap::new())),
            default_model: default_model.unwrap_or_else(|| MODEL_CHAT.to_string()),
        }
    }

    fn send_frame(writer: &Arc<Mutex<W>>, mut frame: Value) {
        if let Some(obj) = frame.as_object_mut() {
            obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        }
        if let Ok(line) = serde_json::to_string(&frame) {
            if let Ok(mut w) = writer.lock() {
                let _ = writeln!(w, "{line}");
                let _ = w.flush();
            }
        }
    }

    fn emit_update(writer: &Arc<Mutex<W>>, session_id: &str, update: Value, meta: Option<Value>) {
        let mut params = json!({ "sessionId": session_id, "update": update });
        if let Some(m) = meta {
            params["_meta"] = m;
        }
        Self::send_frame(writer, json!({ "method": "session/update", "params": params }));
    }

    fn emit_text(writer: &Arc<Mutex<W>>, session_id: &str, text: &str) {
        Self::emit_update(
            writer,
            session_id,
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": text }
            }),
            None,
        );
    }

    fn emit_commands(&self, session_id: &str) {
        Self::emit_update(
            &self.writer,
            session_id,
            json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    { "name": "health", "description": "Check Gemini.app and worker health status" },
                    { "name": "compat", "description": "Check upstream Gemini Desktop release vs tested baseline" },
                    { "name": "chats", "description": "List conversations visible in Gemini.app sidebar" },
                    { "name": "bind", "description": "Bind this session to an existing Gemini.app conversation title", "input": { "hint": "<exact-title>" } },
                    { "name": "new-chat", "description": "Unbind current conversation; next prompt starts a fresh Gemini.app chat" }
                ]
            }),
            None,
        );
    }

    fn session_options(&self, current_model: &str) -> Value {
        let selected = match current_model {
            MODEL_TASK => MODEL_TASK,
            _ => MODEL_CHAT,
        };
        let suffix = self.backend.backend_label();
        let chat_name = format!("Gemini Desktop · Chat ({suffix})");
        let task_name = format!("Gemini Desktop · Task ({suffix})");
        let chat_desc = "Fast exploration & Q&A in Gemini.app Chat mode (uses personal subscription quota)";
        let task_desc = "Autonomous Task mode in Gemini.app with desktop tools & MCP (uses personal subscription quota)";

        json!({
            "configOptions": [{
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": selected,
                "options": [
                    { "value": MODEL_CHAT, "name": chat_name, "description": chat_desc },
                    { "value": MODEL_TASK, "name": task_name, "description": task_desc }
                ]
            }],
            "models": {
                "currentModelId": selected,
                "availableModels": [
                    { "modelId": MODEL_CHAT, "name": chat_name, "description": chat_desc },
                    { "modelId": MODEL_TASK, "name": task_name, "description": task_desc }
                ]
            }
        })
    }

    pub fn serve<R: BufRead>(&self, reader: R) -> Vec<thread::JoinHandle<()>> {
        let mut workers = Vec::new();
        for line_res in reader.lines() {
            let Ok(line) = line_res else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    Self::send_frame(
                        &self.writer,
                        json!({ "id": Value::Null, "error": { "code": -32700, "message": format!("Parse error: {e}") } }),
                    );
                    continue;
                }
            };
            if let Some(handle) = self.handle_message(msg) {
                workers.push(handle);
            }
        }
        workers
    }

    fn handle_message(&self, msg: Value) -> Option<thread::JoinHandle<()>> {
        let method = msg.get("method").and_then(Value::as_str)?;
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
        let has_id = msg.get("id").is_some();
        let rpc_id = msg.get("id").cloned().unwrap_or(Value::Null);

        match method {
            "initialize" => {
                if has_id {
                    Self::send_frame(
                        &self.writer,
                        json!({
                            "id": rpc_id,
                            "result": {
                                "protocolVersion": 1,
                                "agentCapabilities": {
                                    "loadSession": true,
                                    "promptCapabilities": { "embeddedContext": true }
                                },
                                "agentInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
                            }
                        }),
                    );
                }
                None
            }
            "session/new" => {
                // Lazy: NEVER touch Gemini.app UI during T3 provider probing!
                let cwd = params.get("cwd").and_then(Value::as_str).map(String::from);
                match self.sessions.create(Some(&self.default_model), cwd) {
                    Ok(session) => {
                        let mut res = self.session_options(&session.model_id);
                        res["sessionId"] = Value::String(session.id.clone());
                        if has_id {
                            Self::send_frame(&self.writer, json!({ "id": rpc_id, "result": res }));
                        }
                        self.emit_commands(&session.id);
                    }
                    Err(err) => {
                        if has_id {
                            Self::send_frame(
                                &self.writer,
                                json!({ "id": rpc_id, "error": { "code": -32603, "message": err } }),
                            );
                        }
                    }
                }
                None
            }
            "session/load" => {
                let sid = params.get("sessionId").and_then(Value::as_str).unwrap_or("").trim();
                let Some(mut session) = self.sessions.get(sid) else {
                    if has_id {
                        Self::send_frame(
                            &self.writer,
                            json!({ "id": rpc_id, "error": { "code": -32602, "message": format!("Unknown session: {sid}") } }),
                        );
                    }
                    return None;
                };
                if let Some(cwd) = params.get("cwd").and_then(Value::as_str) {
                    if !cwd.is_empty() {
                        session.cwd = Some(cwd.to_string());
                        let _ = self.sessions.save(&session);
                    }
                }
                for m in &session.messages {
                    if m.role == "user" {
                        Self::emit_update(
                            &self.writer,
                            sid,
                            json!({
                                "sessionUpdate": "user_message_chunk",
                                "content": { "type": "text", "text": m.content }
                            }),
                            Some(json!({ "isReplay": true })),
                        );
                    } else if m.role == "assistant" && !m.content.is_empty() {
                        Self::emit_update(
                            &self.writer,
                            sid,
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": m.content }
                            }),
                            Some(json!({ "isReplay": true })),
                        );
                    }
                }
                self.emit_commands(sid);
                if has_id {
                    Self::send_frame(
                        &self.writer,
                        json!({ "id": rpc_id, "result": self.session_options(&session.model_id) }),
                    );
                }
                None
            }
            "session/set_model" | "session/set_config_option" => {
                let sid = params.get("sessionId").and_then(Value::as_str).unwrap_or("").trim();
                let Some(mut session) = self.sessions.get(sid) else {
                    if has_id {
                        Self::send_frame(
                            &self.writer,
                            json!({ "id": rpc_id, "error": { "code": -32602, "message": format!("Unknown session: {sid}") } }),
                        );
                    }
                    return None;
                };
                let (field, selected) = if method == "session/set_model" {
                    ("model", params.get("modelId").and_then(Value::as_str).unwrap_or(MODEL_CHAT))
                } else {
                    (
                        params.get("configId").and_then(Value::as_str).unwrap_or(""),
                        params.get("value").and_then(Value::as_str).unwrap_or(MODEL_CHAT),
                    )
                };
                if field != "model" {
                    if has_id {
                        Self::send_frame(
                            &self.writer,
                            json!({ "id": rpc_id, "error": { "code": -32602, "message": format!("Unsupported config option: {field}") } }),
                        );
                    }
                    return None;
                }
                let normalized = GeminiMode::from_model_id(selected).as_model_id().to_string();
                session.model_id = normalized;
                let _ = self.sessions.save(&session);
                let opts = self.session_options(&session.model_id);
                Self::emit_update(
                    &self.writer,
                    sid,
                    json!({ "sessionUpdate": "config_option_update", "configOptions": opts["configOptions"] }),
                    None,
                );
                if has_id {
                    Self::send_frame(
                        &self.writer,
                        json!({ "id": rpc_id, "result": { "configOptions": opts["configOptions"] } }),
                    );
                }
                None
            }
            "session/cancel" => {
                let sid = params.get("sessionId").and_then(Value::as_str).unwrap_or("").trim();
                if let Ok(map) = self.cancels.lock() {
                    if let Some(flags) = map.get(sid) {
                        for f in flags {
                            f.store(true, Ordering::Relaxed);
                        }
                    }
                }
                if has_id {
                    Self::send_frame(&self.writer, json!({ "id": rpc_id, "result": {} }));
                }
                None
            }
            "session/prompt" => {
                let sid = params.get("sessionId").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let Some(session) = self.sessions.get(&sid) else {
                    if has_id {
                        Self::send_frame(
                            &self.writer,
                            json!({ "id": rpc_id, "error": { "code": -32602, "message": format!("Unknown session: {sid}") } }),
                        );
                    }
                    return None;
                };
                let Some(blocks) = params.get("prompt").and_then(Value::as_array) else {
                    if has_id {
                        Self::send_frame(
                            &self.writer,
                            json!({ "id": rpc_id, "error": { "code": -32602, "message": "session/prompt requires `prompt` array" } }),
                        );
                    }
                    return None;
                };
                let prompt_text = match extract_prompt_text(blocks) {
                    Ok(t) => t,
                    Err(err) => {
                        if has_id {
                            Self::send_frame(
                                &self.writer,
                                json!({ "id": rpc_id, "error": { "code": -32602, "message": err } }),
                            );
                        }
                        return None;
                    }
                };

                let cancel = Arc::new(AtomicBool::new(false));
                if let Ok(mut map) = self.cancels.lock() {
                    map.entry(sid.clone()).or_default().push(Arc::clone(&cancel));
                }

                let backend = Arc::clone(&self.backend);
                let sessions = Arc::clone(&self.sessions);
                let writer = Arc::clone(&self.writer);
                let cancels = Arc::clone(&self.cancels);

                Some(thread::spawn(move || {
                    run_prompt_worker(
                        backend,
                        sessions,
                        writer,
                        cancels,
                        has_id.then_some(rpc_id),
                        session,
                        prompt_text,
                        cancel,
                    );
                }))
            }
            _ => {
                if has_id {
                    Self::send_frame(
                        &self.writer,
                        json!({ "id": rpc_id, "error": { "code": -32601, "message": format!("Unsupported method: {method}") } }),
                    );
                }
                None
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_prompt_worker<W: Write + Send + 'static>(
    backend: Arc<dyn DesktopBackend>,
    sessions: Arc<SessionStore>,
    writer: Arc<Mutex<W>>,
    cancels: Arc<Mutex<HashMap<String, Vec<Arc<AtomicBool>>>>>,
    rpc_id: Option<Value>,
    mut session: SessionRecord,
    prompt_text: String,
    cancel: Arc<AtomicBool>,
) {
    let sid = session.id.clone();

    let cleanup = || {
        if let Ok(mut map) = cancels.lock() {
            if let Some(list) = map.get_mut(&sid) {
                list.retain(|f| !Arc::ptr_eq(f, &cancel));
                if list.is_empty() {
                    map.remove(&sid);
                }
            }
        }
    };

    if prompt_text.trim().is_empty() {
        AcpServer::emit_text(&writer, &sid, "(Empty prompt; nothing sent to Gemini Desktop.)");
        if let Some(id) = rpc_id {
            AcpServer::send_frame(&writer, json!({ "id": id, "result": { "stopReason": "end_turn" } }));
        }
        cleanup();
        return;
    }

    if let Some(slash_reply) = handle_slash(&backend, &sessions, &mut session, &prompt_text) {
        AcpServer::emit_text(&writer, &sid, &slash_reply);
        if let Some(id) = rpc_id {
            AcpServer::send_frame(&writer, json!({ "id": id, "result": { "stopReason": "end_turn" } }));
        }
        cleanup();
        return;
    }

    let mode = GeminiMode::from_model_id(&session.model_id);
    let task_id = format!("t_{}", &Uuid::new_v4().simple().to_string()[..12]);
    let tool_call_id = format!("gd_{task_id}");

    AcpServer::emit_update(
        &writer,
        &sid,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": tool_call_id,
            "title": format!("Gemini Desktop · {} ({})", mode.label(), backend.backend_label()),
            "kind": "other",
            "status": "in_progress"
        }),
        None,
    );

    session.messages.push(StoredMessage {
        role: "user".to_string(),
        content: prompt_text.clone(),
    });
    let _ = sessions.save(&session);

    let req = TurnRequest {
        task_id: task_id.clone(),
        session_id: sid.clone(),
        mode,
        conversation_title: session.conversation_title.clone(),
        title_hint: make_title_hint(&prompt_text, &sid),
        prompt: prompt_text,
        created_at: Utc::now().to_rfc3339(),
    };

    let mut streamed = String::new();
    let mut on_delta = |delta: &str| {
        streamed.push_str(delta);
        AcpServer::emit_text(&writer, &sid, delta);
    };
    let mut on_status = |status_msg: &str| {
        AcpServer::emit_update(
            &writer,
            &sid,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": tool_call_id,
                "title": format!("Gemini Desktop · {status_msg}"),
                "status": "in_progress"
            }),
            None,
        );
    };

    let stop_reason = match backend.run_turn(&req, &cancel, &mut on_delta, &mut on_status) {
        Ok(outcome) => {
            if let Some(title) = outcome.conversation_title.filter(|s| !s.is_empty()) {
                session.conversation_title = Some(title);
            }
            let final_status = match outcome.status {
                TurnStatus::Completed => "completed",
                TurnStatus::NeedsAttention => "completed",
                _ => "failed",
            };
            AcpServer::emit_update(
                &writer,
                &sid,
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": tool_call_id,
                    "title": format!("Gemini Desktop · {:?}", outcome.status),
                    "status": final_status
                }),
                None,
            );

            match outcome.status {
                TurnStatus::Completed => {
                    if streamed.is_empty() && !outcome.text.is_empty() {
                        AcpServer::emit_text(&writer, &sid, &outcome.text);
                        streamed = outcome.text;
                    }
                    session.messages.push(StoredMessage {
                        role: "assistant".to_string(),
                        content: streamed,
                    });
                    let _ = sessions.save(&session);
                    "end_turn"
                }
                TurnStatus::NeedsAttention => {
                    let note = format!(
                        "\n\n[Gemini Desktop requires confirmation in Gemini.app: {}]",
                        outcome.fix.unwrap_or_else(|| "please check Gemini.app on macOS".to_string())
                    );
                    AcpServer::emit_text(&writer, &sid, &note);
                    session.messages.push(StoredMessage {
                        role: "assistant".to_string(),
                        content: format!("{streamed}{note}"),
                    });
                    let _ = sessions.save(&session);
                    "end_turn"
                }
                TurnStatus::Cancelled => "cancelled",
                TurnStatus::TimedOut | TurnStatus::Failed => {
                    let err_text = format!(
                        "\n\nGemini Desktop error ({}): {}",
                        outcome.error.unwrap_or_else(|| "failed".to_string()),
                        outcome.fix.unwrap_or_else(|| "check `/health` for details".to_string())
                    );
                    AcpServer::emit_text(&writer, &sid, &err_text);
                    "end_turn"
                }
            }
        }
        Err(err) => {
            AcpServer::emit_update(
                &writer,
                &sid,
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": tool_call_id,
                    "title": "Gemini Desktop · failed",
                    "status": "failed"
                }),
                None,
            );
            AcpServer::emit_text(&writer, &sid, &format!("Gemini Desktop error: {err}"));
            "end_turn"
        }
    };

    if let Some(id) = rpc_id {
        AcpServer::send_frame(&writer, json!({ "id": id, "result": { "stopReason": stop_reason } }));
    }
    cleanup();
}

fn handle_slash(
    backend: &Arc<dyn DesktopBackend>,
    sessions: &Arc<SessionStore>,
    session: &mut SessionRecord,
    text: &str,
) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next()?.to_ascii_lowercase();
    let arg = parts.next().unwrap_or("").trim();

    match cmd.as_str() {
        "/health" => match backend.health() {
            Ok(h) => {
                let mut lines = vec![
                    format!(
                        "**Gemini Desktop Health**: {}",
                        if h.ready { "READY" } else { "NOT READY" }
                    ),
                    format!("- Mode: `{}` ({})", h.mode, backend.backend_label()),
                    format!("- Stage: `{}`", h.stage),
                    format!("- Accessibility trusted: `{}`", h.ax_trusted),
                    format!(
                        "- Gemini.app running: `{}` (version: `{}`, tested baseline: `{}`{})",
                        h.gemini_running,
                        h.gemini_version.as_deref().unwrap_or("unknown"),
                        h.tested_version,
                        if h.version_drift { ", VERSION DRIFT" } else { "" }
                    ),
                    format!(
                        "- Session conversation: `{}`",
                        session.conversation_title.as_deref().unwrap_or("(new on first message)")
                    ),
                    format!("- Status: {}", h.message),
                ];
                if let Some(host) = h.worker_hostname {
                    lines.push(format!("- Worker host: `{host}` (last seen: {})", h.worker_last_seen.as_deref().unwrap_or("n/a")));
                }
                if let Some(fix) = h.fix {
                    lines.push(format!("- Fix: {fix}"));
                }
                Some(lines.join("\n"))
            }
            Err(e) => Some(format!("Health check failed: {e}")),
        },
        "/compat" => {
            let installed = backend.health().ok().and_then(|h| h.gemini_version);
            let rep = check_compatibility(installed);
            Some(
                [
                    format!("**Gemini Desktop Compatibility**: `{}`", rep.status),
                    format!("- Tested baseline: `{}`", rep.tested_version),
                    format!(
                        "- Installed version: `{}`",
                        rep.installed_version.as_deref().unwrap_or("unknown")
                    ),
                    format!(
                        "- Upstream latest: `{}`",
                        rep.upstream_version.as_deref().unwrap_or("unreachable")
                    ),
                    format!("- Needs AX probe: `{}`", rep.needs_probe),
                    format!("- Note: {}", rep.message),
                ]
                .join("\n"),
            )
        }
        "/chats" => match backend.list_conversations() {
            Ok(chats) => {
                if chats.is_empty() {
                    Some("No conversations visible in Gemini.app sidebar.".to_string())
                } else {
                    let mut lines = vec!["**Gemini.app Conversations**:".to_string()];
                    for c in chats.iter().take(30) {
                        let badge = c
                            .badge
                            .as_deref()
                            .map(|b| format!(" [{b}]"))
                            .unwrap_or_default();
                        lines.push(format!("- {}{badge}", c.title));
                    }
                    lines.push("\nUse `/bind <exact-title>` to attach this session to an existing chat.".to_string());
                    Some(lines.join("\n"))
                }
            }
            Err(e) => Some(format!("Failed to list chats: {e}")),
        },
        "/bind" => {
            if arg.is_empty() {
                Some("Usage: `/bind <exact-conversation-title>` (run `/chats` to inspect titles).".to_string())
            } else {
                session.conversation_title = Some(arg.to_string());
                let _ = sessions.save(session);
                Some(format!("Bound this session to Gemini.app conversation `{arg}`."))
            }
        }
        "/new-chat" => {
            session.conversation_title = None;
            let _ = sessions.save(session);
            Some("Unbound current conversation. The next prompt will start a fresh chat in Gemini.app.".to_string())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ConversationItem, DeltaCallback, HealthReport, StatusCallback, TurnOutcome};
    use std::io::Cursor;

    struct FakeBackend {
        calls: Mutex<Vec<String>>,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl DesktopBackend for FakeBackend {
        fn backend_label(&self) -> String {
            "fake".to_string()
        }

        fn health(&self) -> Result<HealthReport, String> {
            self.calls.lock().unwrap().push("health".to_string());
            Ok(HealthReport {
                ready: true,
                mode: "local".to_string(),
                stage: "ok".to_string(),
                ax_trusted: true,
                gemini_running: true,
                gemini_version: Some("1.150.3".to_string()),
                tested_version: "1.150.3".to_string(),
                version_drift: false,
                window_title: Some("Demo".to_string()),
                worker_hostname: Some("mac-mini".to_string()),
                worker_last_seen: Some("2026-12-01T00:00:00Z".to_string()),
                worker_busy: false,
                message: "ready".to_string(),
                fix: None,
            })
        }

        fn list_conversations(&self) -> Result<Vec<ConversationItem>, String> {
            Ok(vec![ConversationItem {
                title: "Quantum Notes".to_string(),
                badge: None,
                pinned: false,
            }])
        }

        fn run_turn(
            &self,
            req: &TurnRequest,
            _cancel: &Arc<AtomicBool>,
            on_delta: DeltaCallback<'_>,
            _on_status: StatusCallback<'_>,
        ) -> Result<TurnOutcome, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("turn:{:?}:{:?}", req.mode, req.conversation_title));
            on_delta("Hello ");
            on_delta("world!");
            Ok(TurnOutcome {
                task_id: req.task_id.clone(),
                status: TurnStatus::Completed,
                conversation_title: Some(
                    req.conversation_title
                        .clone()
                        .unwrap_or_else(|| "Auto Title".to_string()),
                ),
                text: "Hello world!".to_string(),
                error: None,
                fix: None,
                completed_at: Utc::now().to_rfc3339(),
            })
        }
    }

    #[test]
    fn test_unwrap_prompt_strips_t3_wrappers() {
        let wrapped = "<t3_code_orchestration_instructions>rules</t3_code_orchestration_instructions>\n\n<user_request>\nExplain active inference\n</user_request>\n<runtime_info>meta</runtime_info>";
        assert_eq!(unwrap_prompt(wrapped), "Explain active inference");
    }

    #[test]
    fn test_acp_lazy_session_new_and_streaming_turns() {
        let backend = Arc::new(FakeBackend::new());
        let sessions = Arc::new(SessionStore::open(None).unwrap());
        let out_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));

        struct SharedBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let server = AcpServer::new(backend.clone(), sessions.clone(), SharedBuf(out_buf.clone()), None);
        let init_and_new = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"/tmp\"}}\n"
        );
        for h in server.serve(Cursor::new(init_and_new)) {
            h.join().unwrap();
        }
        assert!(backend.calls.lock().unwrap().is_empty(), "session/new must be lazy");

        let frames: Vec<Value> = String::from_utf8(out_buf.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let sid = frames
            .iter()
            .find(|f| f.get("id") == Some(&json!(2)))
            .unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();

        out_buf.lock().unwrap().clear();
        let turn1 = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": sid,
                "prompt": [{ "type": "text", "text": "<user_request>Hi Gemini</user_request>" }]
            }
        });
        for h in server.serve(Cursor::new(format!("{turn1}\n"))) {
            h.join().unwrap();
        }

        let frames2: Vec<Value> = String::from_utf8(out_buf.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let streamed: String = frames2
            .iter()
            .filter(|f| {
                f.get("method") == Some(&json!("session/update"))
                    && f["params"]["update"]["sessionUpdate"] == json!("agent_message_chunk")
            })
            .filter_map(|f| f["params"]["update"]["content"]["text"].as_str())
            .collect();
        assert_eq!(streamed, "Hello world!");

        // Second turn should carry forward the auto-captured conversation_title
        let s = sessions.get(&sid).unwrap();
        assert_eq!(s.conversation_title.as_deref(), Some("Auto Title"));
    }
}

//! Shared types and backend trait for local macOS AX and remote S3/R2 bucket relay.

use serde::{Deserialize, Serialize};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub const MODEL_CHAT: &str = "gemini-desktop-chat";
pub const MODEL_TASK: &str = "gemini-desktop-task";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GeminiMode {
    Chat,
    Task,
}

impl GeminiMode {
    pub fn from_model_id(model_id: &str) -> Self {
        match model_id.trim() {
            MODEL_TASK | "task" => Self::Task,
            _ => Self::Chat,
        }
    }

    pub fn as_model_id(self) -> &'static str {
        match self {
            Self::Chat => MODEL_CHAT,
            Self::Task => MODEL_TASK,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Chat => "Chat",
            Self::Task => "Task",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthReport {
    pub ready: bool,
    pub mode: String, // "local" | "bucket"
    pub stage: String,
    pub ax_trusted: bool,
    pub gemini_running: bool,
    pub gemini_version: Option<String>,
    #[serde(default)]
    pub tested_version: String,
    #[serde(default)]
    pub version_drift: bool,
    pub window_title: Option<String>,
    pub worker_hostname: Option<String>,
    pub worker_last_seen: Option<String>,
    pub worker_busy: bool,
    pub message: String,
    pub fix: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationItem {
    pub title: String,
    pub badge: Option<String>,
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRequest {
    pub task_id: String,
    pub session_id: String,
    pub mode: GeminiMode,
    /// Existing Gemini.app conversation title to continue, or `None` to start a new chat.
    pub conversation_title: Option<String>,
    /// Desired title hint if starting a new chat (used for logging/diagnostics).
    pub title_hint: String,
    pub prompt: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    NeedsAttention,
    Cancelled,
    TimedOut,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub task_id: String,
    pub status: TurnStatus,
    pub conversation_title: Option<String>,
    pub text: String,
    pub error: Option<String>,
    pub fix: Option<String>,
    pub completed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamSnapshot {
    pub task_id: String,
    pub conversation_title: Option<String>,
    pub text: String,
    pub busy: bool,
    pub needs_attention: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueDoorbell {
    pub schema_version: u32,
    pub updated_at: String,
    pub pending: Vec<DoorbellEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoorbellEntry {
    pub task_id: String,
    pub kind: String, // "turn" | "chats"
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerHeartbeat {
    pub schema_version: u32,
    pub hostname: String,
    pub ready: bool,
    pub stage: String,
    pub ax_trusted: bool,
    pub gemini_running: bool,
    pub gemini_version: Option<String>,
    #[serde(default)]
    pub tested_version: String,
    #[serde(default)]
    pub version_drift: bool,
    pub window_title: Option<String>,
    pub busy: bool,
    pub active_task_id: Option<String>,
    pub updated_at: String,
    pub message: String,
    pub fix: Option<String>,
}

/// Callback invoked whenever new incremental response text is observed.
pub type DeltaCallback<'a> = &'a mut (dyn FnMut(&str) + Send);

/// Status callback for ACP tool_call progress updates.
pub type StatusCallback<'a> = &'a mut (dyn FnMut(&str) + Send);

/// Unified backend interface implemented by macOS local AX driver and remote S3/R2 bucket client.
pub trait DesktopBackend: Send + Sync {
    fn backend_label(&self) -> String;
    fn health(&self) -> Result<HealthReport, String>;
    fn list_conversations(&self) -> Result<Vec<ConversationItem>, String>;
    fn run_turn(
        &self,
        req: &TurnRequest,
        cancel: &Arc<AtomicBool>,
        on_delta: DeltaCallback<'_>,
        on_status: StatusCallback<'_>,
    ) -> Result<TurnOutcome, String>;
}

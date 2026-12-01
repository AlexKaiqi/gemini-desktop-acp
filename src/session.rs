//! Crash-safe per-session JSON persistence (`0o700` dir, `0o600` files) for ACP `session/load`.

use crate::protocol::MODEL_CHAT;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredMessage {
    pub role: String, // "user" | "assistant"
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub model_id: String,
    pub cwd: Option<String>,
    /// Exact Gemini.app conversation title bound to this ACP session (populated lazily on turn 1).
    pub conversation_title: Option<String>,
    pub messages: Vec<StoredMessage>,
    pub created_at: u64,
    pub updated_at: u64,
}

pub struct SessionStore {
    sessions_dir: Option<PathBuf>,
    mem: Mutex<HashMap<String, SessionRecord>>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

impl SessionStore {
    pub fn open(state_dir: Option<PathBuf>) -> Result<Self, String> {
        let sessions_dir = match state_dir {
            Some(base) => {
                let dir = base.join("sessions");
                fs::create_dir_all(&dir)
                    .map_err(|e| format!("failed to create session dir {}: {e}", dir.display()))?;
                set_mode(&base, 0o700);
                set_mode(&dir, 0o700);
                Some(dir)
            }
            None => None,
        };
        Ok(Self {
            sessions_dir,
            mem: Mutex::new(HashMap::new()),
        })
    }

    pub fn create(&self, model_id: Option<&str>, cwd: Option<String>) -> Result<SessionRecord, String> {
        let now = now_secs();
        let rec = SessionRecord {
            id: format!("gd_{}", &Uuid::new_v4().simple().to_string()[..16]),
            model_id: model_id.unwrap_or(MODEL_CHAT).to_string(),
            cwd,
            conversation_title: None,
            messages: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        self.save(&rec)?;
        Ok(rec)
    }

    pub fn get(&self, session_id: &str) -> Option<SessionRecord> {
        if let Some(dir) = &self.sessions_dir {
            let path = dir.join(format!("{}.json", sanitize_id(session_id)));
            let raw = fs::read_to_string(&path).ok()?;
            serde_json::from_str(&raw).ok()
        } else {
            self.mem.lock().ok()?.get(session_id).cloned()
        }
    }

    pub fn save(&self, rec: &SessionRecord) -> Result<(), String> {
        let mut copy = rec.clone();
        copy.updated_at = now_secs();
        if let Some(dir) = &self.sessions_dir {
            let path = dir.join(format!("{}.json", sanitize_id(&copy.id)));
            let tmp = dir.join(format!(
                ".{}.{}.{}.tmp",
                sanitize_id(&copy.id),
                std::process::id(),
                Uuid::new_v4().simple()
            ));
            let json = serde_json::to_string_pretty(&copy)
                .map_err(|e| format!("serialize session: {e}"))?;
            {
                let mut f = fs::File::create(&tmp)
                    .map_err(|e| format!("create tmp {}: {e}", tmp.display()))?;
                set_mode(&tmp, 0o600);
                f.write_all(json.as_bytes())
                    .and_then(|_| f.write_all(b"\n"))
                    .and_then(|_| f.sync_all())
                    .map_err(|e| format!("write tmp {}: {e}", tmp.display()))?;
            }
            fs::rename(&tmp, &path)
                .map_err(|e| format!("rename session {}: {e}", path.display()))?;
            set_mode(&path, 0o600);
        } else if let Ok(mut guard) = self.mem.lock() {
            guard.insert(copy.id.clone(), copy);
        }
        Ok(())
    }
}

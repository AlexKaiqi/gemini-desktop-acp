//! Remote ACP backend that communicates with a macOS worker exclusively through an S3/R2 bucket.
//!
//! Zero inbound ports on either machine—both sides only make outbound HTTPS calls to S3/R2.

use crate::compat::CompatBaseline;
use crate::protocol::{
    ConversationItem, DeltaCallback, DesktopBackend, DoorbellEntry, HealthReport, QueueDoorbell,
    StatusCallback, StreamSnapshot, TurnOutcome, TurnRequest, TurnStatus, WorkerHeartbeat,
};
use crate::s3::{GetObjectOutcome, S3Client};
use chrono::Utc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const KEY_DOORBELL: &str = "queue/latest.json";
pub const KEY_HEARTBEAT: &str = "status/heartbeat.json";

pub fn key_req(task_id: &str) -> String {
    format!("tasks/{task_id}.req.json")
}

pub fn key_stream(task_id: &str) -> String {
    format!("tasks/{task_id}.stream.json")
}

pub fn key_res(task_id: &str) -> String {
    format!("tasks/{task_id}.res.json")
}

pub fn key_cancel(task_id: &str) -> String {
    format!("tasks/{task_id}.cancel.json")
}

pub struct BucketBackend {
    s3: S3Client,
    label: String,
    poll_interval: Duration,
    turn_timeout: Duration,
}

impl BucketBackend {
    pub fn new(s3: S3Client, label: Option<String>) -> Self {
        let lbl = label.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
            format!("via bucket {}", s3.config().bucket)
        });
        Self {
            s3,
            label: lbl,
            poll_interval: Duration::from_millis(900),
            turn_timeout: Duration::from_secs(900),
        }
    }

    fn ring_doorbell(&self, task_id: &str, kind: &str) -> Result<(), String> {
        let mut doorbell = self
            .s3
            .get_json::<QueueDoorbell>(KEY_DOORBELL)?
            .unwrap_or_else(|| QueueDoorbell {
                schema_version: 1,
                updated_at: Utc::now().to_rfc3339(),
                pending: Vec::new(),
            });
        // Keep only the most recent 24 entries to keep the doorbell tiny.
        if doorbell.pending.len() >= 24 {
            let drain = doorbell.pending.len() - 23;
            doorbell.pending.drain(0..drain);
        }
        doorbell.pending.push(DoorbellEntry {
            task_id: task_id.to_string(),
            kind: kind.to_string(),
            created_at: Utc::now().to_rfc3339(),
        });
        doorbell.updated_at = Utc::now().to_rfc3339();
        self.s3.put_json(KEY_DOORBELL, &doorbell)?;
        Ok(())
    }
}

impl DesktopBackend for BucketBackend {
    fn backend_label(&self) -> String {
        self.label.clone()
    }

    fn health(&self) -> Result<HealthReport, String> {
        let local_tested = CompatBaseline::embedded().tested_gemini_version;
        let Some(hb) = self.s3.get_json::<WorkerHeartbeat>(KEY_HEARTBEAT)? else {
            return Ok(HealthReport {
                ready: false,
                mode: "bucket".to_string(),
                stage: "worker_offline".to_string(),
                ax_trusted: false,
                gemini_running: false,
                gemini_version: None,
                tested_version: local_tested,
                version_drift: false,
                window_title: None,
                worker_hostname: None,
                worker_last_seen: None,
                worker_busy: false,
                message: format!(
                    "Connected to bucket `{}` (prefix `{}`), but no macOS worker heartbeat found yet.",
                    self.s3.config().bucket,
                    self.s3.config().prefix
                ),
                fix: Some("Start `gemini-desktop-acp worker` on your Mac mini.".to_string()),
            });
        };

        let stale = chrono::DateTime::parse_from_rfc3339(&hb.updated_at)
            .ok()
            .map(|dt| (Utc::now() - dt.with_timezone(&Utc)).num_seconds() > 180)
            .unwrap_or(false);

        let ready = hb.ready && !stale;
        let stage = if stale {
            "worker_stale".to_string()
        } else {
            hb.stage
        };
        let message = if stale {
            format!(
                "Last heartbeat from `{}` was at {} (>180s ago); macOS worker may be asleep or stopped.",
                hb.hostname, hb.updated_at
            )
        } else {
            hb.message
        };

        let tested_version = if hb.tested_version.is_empty() {
            local_tested
        } else {
            hb.tested_version
        };
        let version_drift = hb.version_drift
            || hb
                .gemini_version
                .as_deref()
                .map(|v| !tested_version.is_empty() && v != tested_version)
                .unwrap_or(false);

        Ok(HealthReport {
            ready,
            mode: "bucket".to_string(),
            stage,
            ax_trusted: hb.ax_trusted,
            gemini_running: hb.gemini_running,
            gemini_version: hb.gemini_version,
            tested_version,
            version_drift,
            window_title: hb.window_title,
            worker_hostname: Some(hb.hostname),
            worker_last_seen: Some(hb.updated_at),
            worker_busy: hb.busy,
            message,
            fix: hb.fix,
        })
    }

    fn list_conversations(&self) -> Result<Vec<ConversationItem>, String> {
        let task_id = format!("chats_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let req = serde_json::json!({
            "task_id": task_id,
            "kind": "chats",
            "created_at": Utc::now().to_rfc3339(),
        });
        self.s3.put_json(&key_req(&task_id), &req)?;
        self.ring_doorbell(&task_id, "chats")?;

        let deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < deadline {
            if let Some(items) = self.s3.get_json::<Vec<ConversationItem>>(&key_res(&task_id))? {
                let _ = self.s3.delete_object(&key_req(&task_id));
                let _ = self.s3.delete_object(&key_res(&task_id));
                return Ok(items);
            }
            thread::sleep(Duration::from_millis(600));
        }
        let _ = self.s3.delete_object(&key_req(&task_id));
        Err("timed out waiting for macOS worker to list Gemini.app conversations".to_string())
    }

    fn run_turn(
        &self,
        req: &TurnRequest,
        cancel: &Arc<AtomicBool>,
        on_delta: DeltaCallback<'_>,
        on_status: StatusCallback<'_>,
    ) -> Result<TurnOutcome, String> {
        on_status(&format!("Uploading task {} to bucket", req.task_id));
        self.s3.put_json(&key_req(&req.task_id), req)?;
        self.ring_doorbell(&req.task_id, "turn")?;
        on_status("Waiting for macOS Gemini.app worker");

        let start = Instant::now();
        let mut last_stream_etag: Option<String> = None;
        let mut emitted = String::new();
        let mut announced_streaming = false;

        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = self.s3.put_json(
                    &key_cancel(&req.task_id),
                    &serde_json::json!({ "cancelled_at": Utc::now().to_rfc3339() }),
                );
                return Ok(TurnOutcome {
                    task_id: req.task_id.clone(),
                    status: TurnStatus::Cancelled,
                    conversation_title: req.conversation_title.clone(),
                    text: emitted,
                    error: None,
                    fix: None,
                    completed_at: Utc::now().to_rfc3339(),
                });
            }

            // 1. Check incremental streaming snapshot (Class B with ETag)
            if let Ok(GetObjectOutcome::Found { body, etag }) =
                self.s3.get_object(&key_stream(&req.task_id), last_stream_etag.as_deref())
            {
                last_stream_etag = etag;
                if let Ok(snap) = serde_json::from_slice::<StreamSnapshot>(&body) {
                    if !announced_streaming {
                        on_status("Gemini.app is generating response");
                        announced_streaming = true;
                    }
                    if let Some(suffix) = snap.text.strip_prefix(&emitted) {
                        if !suffix.is_empty() {
                            on_delta(suffix);
                            emitted.push_str(suffix);
                        }
                    } else if emitted.is_empty() && !snap.text.is_empty() {
                        on_delta(&snap.text);
                        emitted = snap.text;
                    }
                }
            }

            // 2. Check terminal result (Class B)
            if let Some(outcome) = self.s3.get_json::<TurnOutcome>(&key_res(&req.task_id))? {
                if let Some(suffix) = outcome.text.strip_prefix(&emitted) {
                    if !suffix.is_empty() {
                        on_delta(suffix);
                    }
                } else if emitted.is_empty() && !outcome.text.is_empty() {
                    on_delta(&outcome.text);
                }
                // Best-effort cleanup so bucket stays clean
                let _ = self.s3.delete_object(&key_req(&req.task_id));
                let _ = self.s3.delete_object(&key_stream(&req.task_id));
                let _ = self.s3.delete_object(&key_res(&req.task_id));
                return Ok(outcome);
            }

            if start.elapsed() >= self.turn_timeout {
                return Ok(TurnOutcome {
                    task_id: req.task_id.clone(),
                    status: TurnStatus::TimedOut,
                    conversation_title: req.conversation_title.clone(),
                    text: emitted,
                    error: Some("bucket_wait_timeout".to_string()),
                    fix: Some("Check whether `gemini-desktop-acp worker` is running on macOS.".to_string()),
                    completed_at: Utc::now().to_rfc3339(),
                });
            }

            thread::sleep(self.poll_interval);
        }
    }
}

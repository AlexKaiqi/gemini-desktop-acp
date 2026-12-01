//! Outbound-only macOS worker that polls an S3/R2 bucket doorbell and drives local `Gemini.app`.
//!
//! Free-tier friendly by construction:
//! - Idle loop polls `GET queue/latest.json` with `If-None-Match` (S3/R2 Class B: 10M free/mo).
//! - Heartbeat writes `PUT status/heartbeat.json` once per 60s (~43k Class A/mo, <5% of 1M free).
//! - Zero inbound ports opened on macOS.

use crate::bucket_client::{key_cancel, key_req, key_res, key_stream, KEY_DOORBELL, KEY_HEARTBEAT};
use crate::macos_ax::LocalMacBackend;
use crate::protocol::{
    DesktopBackend, QueueDoorbell, StreamSnapshot, TurnOutcome, TurnRequest, TurnStatus,
    WorkerHeartbeat,
};
use crate::s3::{GetObjectOutcome, S3Client};
use chrono::Utc;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub struct WorkerOptions {
    pub poll_interval: Duration,
    pub heartbeat_interval: Duration,
    pub stream_flush_interval: Duration,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(2),
            heartbeat_interval: Duration::from_secs(60),
            stream_flush_interval: Duration::from_millis(1200),
        }
    }
}

pub fn run_worker(s3: S3Client, opts: WorkerOptions) -> Result<(), String> {
    let local = LocalMacBackend::new();
    let mut processed: HashSet<String> = HashSet::new();
    let mut last_etag: Option<String> = None;
    let mut last_heartbeat = Instant::now() - opts.heartbeat_interval;

    eprintln!(
        "[gemini-desktop-worker] started (bucket={}, prefix={}, poll={}ms)",
        s3.config().bucket,
        s3.config().prefix,
        opts.poll_interval.as_millis()
    );

    // On startup, mark any already-existing pending doorbell entries as seen if older than 5 min
    if let Ok(Some(existing)) = s3.get_json::<QueueDoorbell>(KEY_DOORBELL) {
        let now = Utc::now();
        for entry in existing.pending {
            let too_old = chrono::DateTime::parse_from_rfc3339(&entry.created_at)
                .ok()
                .map(|dt| (now - dt.with_timezone(&Utc)).num_seconds() > 300)
                .unwrap_or(true);
            if too_old {
                processed.insert(entry.task_id);
            }
        }
    }

    loop {
        if last_heartbeat.elapsed() >= opts.heartbeat_interval {
            publish_heartbeat(&s3, &local, false, None);
            last_heartbeat = Instant::now();
        }

        match s3.get_object(KEY_DOORBELL, last_etag.as_deref()) {
            Ok(GetObjectOutcome::NotModified) | Ok(GetObjectOutcome::NotFound) => {}
            Ok(GetObjectOutcome::Found { body, etag }) => {
                last_etag = etag;
                if let Ok(doorbell) = serde_json::from_slice::<QueueDoorbell>(&body) {
                    for entry in doorbell.pending {
                        if processed.contains(&entry.task_id) {
                            continue;
                        }
                        processed.insert(entry.task_id.clone());
                        if processed.len() > 256 {
                            processed.clear();
                            processed.insert(entry.task_id.clone());
                        }
                        if entry.kind == "chats" {
                            handle_chats_request(&s3, &local, &entry.task_id);
                        } else {
                            publish_heartbeat(&s3, &local, true, Some(entry.task_id.clone()));
                            handle_turn_request(&s3, &local, &entry.task_id, opts.stream_flush_interval);
                            publish_heartbeat(&s3, &local, false, None);
                            last_heartbeat = Instant::now();
                        }
                    }
                }
            }
            Err(err) => {
                eprintln!("[gemini-desktop-worker] doorbell poll error: {err}");
                thread::sleep(Duration::from_secs(3));
            }
        }

        thread::sleep(opts.poll_interval);
    }
}

fn publish_heartbeat(s3: &S3Client, local: &LocalMacBackend, busy: bool, active_task_id: Option<String>) {
    match local.health() {
        Ok(h) => {
            let hb = WorkerHeartbeat {
                schema_version: 1,
                hostname: h.worker_hostname.unwrap_or_else(|| "macos".to_string()),
                ready: h.ready,
                stage: h.stage,
                ax_trusted: h.ax_trusted,
                gemini_running: h.gemini_running,
                gemini_version: h.gemini_version,
                tested_version: h.tested_version,
                version_drift: h.version_drift,
                window_title: h.window_title,
                busy,
                active_task_id,
                updated_at: Utc::now().to_rfc3339(),
                message: h.message,
                fix: h.fix,
            };
            if let Err(err) = s3.put_json(KEY_HEARTBEAT, &hb) {
                eprintln!("[gemini-desktop-worker] heartbeat write failed: {err}");
            }
        }
        Err(err) => {
            eprintln!("[gemini-desktop-worker] health check failed: {err}");
        }
    }
}

fn handle_chats_request(s3: &S3Client, local: &LocalMacBackend, task_id: &str) {
    let items = local.list_conversations().unwrap_or_default();
    if let Err(err) = s3.put_json(&key_res(task_id), &items) {
        eprintln!("[gemini-desktop-worker] failed writing chats result {task_id}: {err}");
    }
}

fn handle_turn_request(
    s3: &S3Client,
    local: &LocalMacBackend,
    task_id: &str,
    stream_flush_interval: Duration,
) {
    let req: TurnRequest = match s3.get_json(&key_req(task_id)) {
        Ok(Some(r)) => r,
        Ok(None) => return, // Already cleaned up or expired
        Err(err) => {
            eprintln!("[gemini-desktop-worker] failed reading req {task_id}: {err}");
            return;
        }
    };

    eprintln!(
        "[gemini-desktop-worker] executing task={} mode={:?} conv={:?}",
        req.task_id, req.mode, req.conversation_title
    );

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_checker_flag = Arc::clone(&cancel);
    let cancel_stop = Arc::new(AtomicBool::new(false));
    let cancel_stop_bg = Arc::clone(&cancel_stop);
    let s3_cancel_cfg = s3.config().clone();
    let tid_bg = req.task_id.clone();

    let cancel_thread = thread::spawn(move || {
        let Ok(c_s3) = S3Client::new(s3_cancel_cfg) else {
            return;
        };
        while !cancel_stop_bg.load(Ordering::Relaxed) {
            if let Ok(GetObjectOutcome::Found { .. }) = c_s3.get_object(&key_cancel(&tid_bg), None) {
                cancel_checker_flag.store(true, Ordering::Relaxed);
                let _ = c_s3.delete_object(&key_cancel(&tid_bg));
                break;
            }
            thread::sleep(Duration::from_secs(2));
        }
    });

    let mut accumulated = String::new();
    let mut last_flush = Instant::now() - stream_flush_interval;
    let mut on_delta = |delta: &str| {
        accumulated.push_str(delta);
        if last_flush.elapsed() >= stream_flush_interval {
            let snap = StreamSnapshot {
                task_id: req.task_id.clone(),
                conversation_title: req.conversation_title.clone(),
                text: accumulated.clone(),
                busy: true,
                needs_attention: false,
                updated_at: Utc::now().to_rfc3339(),
            };
            let _ = s3.put_json(&key_stream(&req.task_id), &snap);
            last_flush = Instant::now();
        }
    };
    let mut on_status = |msg: &str| {
        eprintln!("[gemini-desktop-worker] task={} status: {msg}", req.task_id);
    };

    let outcome = match local.run_turn(&req, &cancel, &mut on_delta, &mut on_status) {
        Ok(o) => o,
        Err(err) => TurnOutcome {
            task_id: req.task_id.clone(),
            status: TurnStatus::Failed,
            conversation_title: req.conversation_title.clone(),
            text: accumulated,
            error: Some("local_driver_error".to_string()),
            fix: Some(err),
            completed_at: Utc::now().to_rfc3339(),
        },
    };

    cancel_stop.store(true, Ordering::Relaxed);
    let _ = cancel_thread.join();

    if let Err(err) = s3.put_json(&key_res(&req.task_id), &outcome) {
        eprintln!("[gemini-desktop-worker] failed writing result {}: {err}", req.task_id);
    } else {
        eprintln!(
            "[gemini-desktop-worker] completed task={} status={:?} chars={}",
            req.task_id,
            outcome.status,
            outcome.text.len()
        );
    }
}

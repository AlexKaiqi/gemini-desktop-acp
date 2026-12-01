//! CLI entry point for `gemini-desktop-acp`.

mod acp;
mod bucket_client;
mod compat;
mod macos_ax;
mod protocol;
mod s3;
mod session;
mod worker;

use crate::acp::AcpServer;
use crate::bucket_client::BucketBackend;
use crate::compat::{check_compatibility, CompatBaseline};
use crate::macos_ax::{dump_ax_tree, probe_ax_selectors, LocalMacBackend};
use crate::protocol::{DesktopBackend, GeminiMode, TurnRequest, MODEL_CHAT, MODEL_TASK};
use crate::s3::{BucketConfig, S3Client};
use crate::session::SessionStore;
use crate::worker::WorkerOptions;
use chrono::Utc;
use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

fn print_help() {
    eprintln!(
        r#"gemini-desktop-acp {}
Lightweight native Rust ACP v1 server for Google Gemini Desktop (Gemini.app)

USAGE:
  gemini-desktop-acp [acp] [OPTIONS]       Run ACP v1 stdio JSON-RPC server (default)
  gemini-desktop-acp worker [OPTIONS]      Run outbound-only macOS worker polling an S3/R2 bucket
  gemini-desktop-acp doctor [OPTIONS]      Check local Gemini.app or remote bucket worker health
  gemini-desktop-acp check-compat [OPTS]   Compare upstream Gemini Desktop release vs tested baseline
  gemini-desktop-acp probe-ax [--json]     Read-only check of Gemini.app macOS AX UI selectors
  gemini-desktop-acp chats [OPTIONS]       List conversations in Gemini.app
  gemini-desktop-acp send [OPTIONS] <MSG>  Send one prompt and stream reply to stdout
  gemini-desktop-acp dump-ax [--depth N]   Inspect macOS Gemini.app Accessibility tree
  gemini-desktop-acp --version             Print binary and tested Gemini.app baseline version

BACKEND OPTIONS:
  --backend <local|bucket>     Default: `local` on macOS, `bucket` on Linux
  --bucket-config <PATH>       Path to bucket.conf (default: ~/.config/gemini-desktop-acp/bucket.conf)
  --rclone-config <PATH>       Read S3/R2 endpoint & keys from an existing rclone.conf
  --rclone-remote <NAME>       Section name inside rclone.conf (e.g. `my-r2`)
  --bucket <NAME>              Override S3/R2 bucket name
  --prefix <PREFIX>            Key prefix inside bucket (default: gemini-desktop-acp/)
  --label <TEXT>               Label shown in ACP model picker

ACP OPTIONS:
  --default-mode <chat|task>   Default Gemini.app mode (default: chat)
  --state-dir <DIR>            Session persistence dir (default: ~/.local/share/gemini-desktop-acp)
  --in-memory                  Keep sessions in memory only (for tests)

WORKER OPTIONS:
  --poll-ms <MS>               Doorbell poll interval in ms (default: 2000)
  --heartbeat-sec <SEC>        Heartbeat publish interval in sec (default: 60)
"#,
        env!("CARGO_PKG_VERSION")
    );
}

#[derive(Default)]
struct CliArgs {
    command: String,
    backend: Option<String>,
    bucket_config: Option<PathBuf>,
    rclone_config: Option<PathBuf>,
    rclone_remote: Option<String>,
    bucket: Option<String>,
    prefix: Option<String>,
    label: Option<String>,
    default_mode: Option<String>,
    state_dir: Option<PathBuf>,
    in_memory: bool,
    json: bool,
    chat_title: Option<String>,
    poll_ms: Option<u64>,
    heartbeat_sec: Option<u64>,
    depth: Option<usize>,
    positional: Vec<String>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut raw: Vec<String> = env::args().skip(1).collect();
    let mut out = CliArgs::default();

    if let Some(first) = raw.first() {
        if matches!(
            first.as_str(),
            "acp"
                | "worker"
                | "doctor"
                | "check-compat"
                | "probe-ax"
                | "chats"
                | "send"
                | "dump-ax"
                | "version"
                | "-V"
                | "--version"
                | "help"
                | "-h"
                | "--help"
        ) {
            out.command = raw.remove(0);
        } else {
            out.command = "acp".to_string();
        }
    } else {
        out.command = "acp".to_string();
    }

    let mut i = 0;
    while i < raw.len() {
        let arg = raw[i].as_str();
        let next_val = |idx: &mut usize, flag: &str| -> Result<String, String> {
            *idx += 1;
            raw.get(*idx)
                .cloned()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match arg {
            "-h" | "--help" => {
                out.command = "help".to_string();
                return Ok(out);
            }
            "--backend" => out.backend = Some(next_val(&mut i, "--backend")?),
            "--bucket-config" => out.bucket_config = Some(PathBuf::from(next_val(&mut i, "--bucket-config")?)),
            "--rclone-config" => out.rclone_config = Some(PathBuf::from(next_val(&mut i, "--rclone-config")?)),
            "--rclone-remote" => out.rclone_remote = Some(next_val(&mut i, "--rclone-remote")?),
            "--bucket" => out.bucket = Some(next_val(&mut i, "--bucket")?),
            "--prefix" => out.prefix = Some(next_val(&mut i, "--prefix")?),
            "--label" => out.label = Some(next_val(&mut i, "--label")?),
            "--default-mode" | "--mode" => out.default_mode = Some(next_val(&mut i, arg)?),
            "--state-dir" => out.state_dir = Some(PathBuf::from(next_val(&mut i, "--state-dir")?)),
            "--chat" | "--title" => out.chat_title = Some(next_val(&mut i, arg)?),
            "--in-memory" => out.in_memory = true,
            "--json" => out.json = true,
            "--poll-ms" => {
                out.poll_ms = Some(
                    next_val(&mut i, "--poll-ms")?
                        .parse()
                        .map_err(|_| "invalid --poll-ms")?,
                )
            }
            "--heartbeat-sec" => {
                out.heartbeat_sec = Some(
                    next_val(&mut i, "--heartbeat-sec")?
                        .parse()
                        .map_err(|_| "invalid --heartbeat-sec")?,
                )
            }
            "--depth" => {
                out.depth = Some(
                    next_val(&mut i, "--depth")?
                        .parse()
                        .map_err(|_| "invalid --depth")?,
                )
            }
            other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
            pos => out.positional.push(pos.to_string()),
        }
        i += 1;
    }
    Ok(out)
}

fn default_state_dir() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/share/gemini-desktop-acp")
}

fn build_s3(args: &CliArgs) -> Result<S3Client, String> {
    let cfg = BucketConfig::load(
        args.bucket_config.as_deref(),
        args.rclone_config.as_deref(),
        args.rclone_remote.as_deref(),
        args.bucket.as_deref(),
        args.prefix.as_deref(),
    )?;
    S3Client::new(cfg)
}

fn build_backend(args: &CliArgs) -> Result<Arc<dyn DesktopBackend>, String> {
    let mode = args
        .backend
        .clone()
        .or_else(|| env::var("GEMINI_DESKTOP_ACP_BACKEND").ok())
        .unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "local".to_string()
            } else {
                "bucket".to_string()
            }
        });

    match mode.as_str() {
        "local" => Ok(Arc::new(LocalMacBackend::new())),
        "bucket" | "s3" | "r2" => {
            let s3 = build_s3(args)?;
            Ok(Arc::new(BucketBackend::new(s3, args.label.clone())))
        }
        other => Err(format!("unsupported --backend `{other}` (expected `local` or `bucket`)")),
    }
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    match args.command.as_str() {
        "help" | "-h" | "--help" => {
            print_help();
            Ok(())
        }
        "version" | "-V" | "--version" => {
            let b = CompatBaseline::embedded();
            println!(
                "gemini-desktop-acp {} (tested Gemini.app {})",
                env!("CARGO_PKG_VERSION"),
                b.tested_gemini_version
            );
            Ok(())
        }
        "check-compat" => {
            let installed = build_backend(&args)
                .ok()
                .and_then(|b| b.health().ok())
                .and_then(|h| h.gemini_version);
            let rep = check_compatibility(installed);
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "[{}] tested={} installed={} upstream={}",
                    rep.status,
                    rep.tested_version,
                    rep.installed_version.as_deref().unwrap_or("unknown"),
                    rep.upstream_version.as_deref().unwrap_or("unreachable")
                );
                println!("{}", rep.message);
            }
            Ok(())
        }
        "probe-ax" => {
            let rep = probe_ax_selectors();
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rep).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "[{}] gemini={} tested={} drift={}",
                    if rep.ok { "OK" } else { "FAILED" },
                    rep.gemini_version.as_deref().unwrap_or("unknown"),
                    rep.tested_version,
                    rep.version_drift
                );
                for s in &rep.selectors {
                    println!("  - {}: {}", s.name, if s.found { "FOUND" } else { "MISSING" });
                }
                if let Some(err) = &rep.error {
                    println!("error: {err}");
                }
            }
            if rep.ok {
                Ok(())
            } else {
                Err(String::new())
            }
        }
        "dump-ax" => {
            let tree = dump_ax_tree(args.depth.unwrap_or(14))?;
            println!("{tree}");
            Ok(())
        }
        "doctor" => {
            let backend = build_backend(&args)?;
            let report = backend.health()?;
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
                );
            } else {
                println!(
                    "[{}] mode={} stage={} ax_trusted={} gemini_running={} version={}",
                    if report.ready { "READY" } else { "NOT READY" },
                    report.mode,
                    report.stage,
                    report.ax_trusted,
                    report.gemini_running,
                    report.gemini_version.as_deref().unwrap_or("unknown")
                );
                println!("message: {}", report.message);
                if let Some(fix) = &report.fix {
                    println!("fix: {fix}");
                }
            }
            if report.ready {
                Ok(())
            } else {
                Err(String::new())
            }
        }
        "chats" => {
            let backend = build_backend(&args)?;
            let items = backend.list_conversations()?;
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&items).map_err(|e| e.to_string())?
                );
            } else if items.is_empty() {
                println!("(no conversations)");
            } else {
                for c in items {
                    println!(
                        "{}{}",
                        c.title,
                        c.badge.as_deref().map(|b| format!(" [{b}]")).unwrap_or_default()
                    );
                }
            }
            Ok(())
        }
        "send" => {
            let msg = args.positional.join(" ");
            if msg.trim().is_empty() {
                return Err("usage: gemini-desktop-acp send [OPTIONS] <message>".into());
            }
            let backend = build_backend(&args)?;
            let mode = match args.default_mode.as_deref() {
                Some("task") | Some(MODEL_TASK) => GeminiMode::Task,
                _ => GeminiMode::Chat,
            };
            let req = TurnRequest {
                task_id: format!("cli_{}", &Uuid::new_v4().simple().to_string()[..10]),
                session_id: "cli".to_string(),
                mode,
                conversation_title: args.chat_title.clone(),
                title_hint: "CLI".to_string(),
                prompt: msg,
                created_at: Utc::now().to_rfc3339(),
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let mut streamed = false;
            let mut on_delta = |chunk: &str| {
                streamed = true;
                print!("{chunk}");
                let _ = io::Write::flush(&mut io::stdout());
            };
            let mut on_status = |s: &str| eprintln!("[status] {s}");
            let outcome = backend.run_turn(&req, &cancel, &mut on_delta, &mut on_status)?;
            if !streamed && !outcome.text.is_empty() {
                println!("{}", outcome.text);
            } else if streamed {
                println!();
            }
            if let Some(err) = outcome.error {
                return Err(format!("{err}: {}", outcome.fix.unwrap_or_default()));
            }
            Ok(())
        }
        "worker" => {
            if !cfg!(target_os = "macos") {
                return Err("`worker` must run on macOS where Gemini.app is installed.".into());
            }
            let s3 = build_s3(&args)?;
            let mut opts = WorkerOptions::default();
            if let Some(ms) = args.poll_ms {
                opts.poll_interval = Duration::from_millis(ms.max(500));
            }
            if let Some(sec) = args.heartbeat_sec {
                opts.heartbeat_interval = Duration::from_secs(sec.max(15));
            }
            worker::run_worker(s3, opts)
        }
        "acp" => {
            let backend = build_backend(&args)?;
            let state_dir = if args.in_memory {
                None
            } else {
                Some(args.state_dir.unwrap_or_else(default_state_dir))
            };
            let sessions = Arc::new(SessionStore::open(state_dir)?);
            let default_model = match args.default_mode.as_deref() {
                Some("task") | Some(MODEL_TASK) => Some(MODEL_TASK.to_string()),
                _ => Some(MODEL_CHAT.to_string()),
            };
            let server = AcpServer::new(backend, sessions, io::stdout(), default_model);
            let stdin = io::stdin();
            let handles = server.serve(stdin.lock());
            for h in handles {
                let _ = h.join();
            }
            Ok(())
        }
        other => Err(format!("unknown subcommand: {other}")),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("gemini-desktop-acp: {msg}");
            }
            ExitCode::FAILURE
        }
    }
}

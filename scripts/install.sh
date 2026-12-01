#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd -P)"
BIN_DIR="${GEMINI_DESKTOP_ACP_BIN_DIR:-$HOME/.local/bin}"
BIN_PATH="$BIN_DIR/gemini-desktop-acp"

DO_BUILD=1
DO_T3=0
DO_WORKER=0
BACKEND=""
LABEL=""
BUCKET_CONFIG=""
T3_SETTINGS="${T3CODE_HOME:-$HOME/.t3}/userdata/settings.json"

usage() {
  cat <<'EOF'
Usage: scripts/install.sh [options]

Build and install `gemini-desktop-acp` into ~/.local/bin.

Options:
  --skip-build             Skip `cargo build --release` (use existing binary)
  --t3-setup               Register `gemini_desktop` in ~/.t3/userdata/settings.json
  --backend <local|bucket> Backend for T3 setup (default: local on macOS, bucket on Linux)
  --label <text>           Optional display suffix in model picker (e.g. "Mac mini")
  --bucket-config <path>   Explicit bucket.conf path passed to ACP/worker
  --install-worker         (macOS only) Install & start LaunchAgent `io.gemini-desktop-acp.worker`
  -h, --help               Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --skip-build) DO_BUILD=0; shift ;;
    --t3-setup) DO_T3=1; shift ;;
    --install-worker) DO_WORKER=1; shift ;;
    --backend) BACKEND="$2"; shift 2 ;;
    --label) LABEL="$2"; shift 2 ;;
    --bucket-config) BUCKET_CONFIG="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [[ -z "$BACKEND" ]]; then
  if [[ "$(uname -s)" == "Darwin" ]]; then
    BACKEND="local"
  else
    BACKEND="bucket"
  fi
fi

if [[ "$DO_BUILD" == "1" ]]; then
  echo "[build] cargo build --release ..."
  (cd "$REPO_ROOT" && cargo build --release)
  mkdir -p "$BIN_DIR"
  TMP_BIN="$BIN_PATH.tmp.$$"
  cp "$REPO_ROOT/target/release/gemini-desktop-acp" "$TMP_BIN"
  chmod 755 "$TMP_BIN"
  mv -f "$TMP_BIN" "$BIN_PATH"
  echo "[install] installed $BIN_PATH"
fi

if [[ "$DO_WORKER" == "1" ]]; then
  if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "Error: --install-worker is only supported on macOS." >&2
    exit 2
  fi
  PLIST="$HOME/Library/LaunchAgents/io.gemini-desktop-acp.worker.plist"
  LOG_DIR="$HOME/.local/share/gemini-desktop-acp"
  mkdir -p "$HOME/Library/LaunchAgents" "$LOG_DIR"
  chmod 700 "$LOG_DIR"

  EXTRA_ARGS=""
  if [[ -n "$BUCKET_CONFIG" ]]; then
    EXTRA_ARGS="    <string>--bucket-config</string>
    <string>$BUCKET_CONFIG</string>"
  fi

  cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>io.gemini-desktop-acp.worker</string>
  <key>ProgramArguments</key>
  <array>
    <string>$BIN_PATH</string>
    <string>worker</string>
$EXTRA_ARGS
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>$LOG_DIR/worker.log</string>
  <key>StandardErrorPath</key>
  <string>$LOG_DIR/worker.err.log</string>
</dict>
</plist>
EOF
  plutil -lint "$PLIST" >/dev/null
  launchctl bootout "gui/$(id -u)" "$PLIST" >/dev/null 2>&1 || true
  launchctl bootstrap "gui/$(id -u)" "$PLIST"
  echo "[worker] started LaunchAgent io.gemini-desktop-acp.worker ($PLIST)"
fi

if [[ "$DO_T3" == "1" ]]; then
  python3 - "$T3_SETTINGS" "$BIN_PATH" "$BACKEND" "$LABEL" "$BUCKET_CONFIG" <<'PY'
import json, shutil, sys
from pathlib import Path

settings_path = Path(sys.argv[1]).expanduser()
bin_path = sys.argv[2]
backend = sys.argv[3]
label = sys.argv[4]
bucket_cfg = sys.argv[5]

settings_path.parent.mkdir(parents=True, exist_ok=True)
backup = settings_path.with_name("settings.json.before-gemini-desktop-acp")
if settings_path.is_file() and not backup.exists():
    shutil.copy2(settings_path, backup)

doc = json.loads(settings_path.read_text(encoding="utf-8")) if settings_path.is_file() else {}
instances = doc.setdefault("providerInstances", {})

args = ["--backend", backend]
if bucket_cfg:
    args.extend(["--bucket-config", bucket_cfg])
if label:
    args.extend(["--label", label])

instances["gemini_desktop"] = {
    "driver": "acpRegistry",
    "displayName": "Gemini Desktop",
    "enabled": True,
    "config": {
        "source": "local",
        "commandPath": bin_path,
        "commandArgs": args,
    },
}

tmp = settings_path.with_suffix(".json.tmp")
tmp.write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
tmp.replace(settings_path)
print(f"[t3] updated {settings_path} (gemini_desktop -> {bin_path} {' '.join(args)})")
PY
fi

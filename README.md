# gemini-desktop-acp

A lightweight, single-binary Rust [Agent Client Protocol (ACP v1)](https://agentclientprotocol.com/) server for **Google Gemini Desktop (`Gemini.app`)**—designed to use your personal Google AI subscription quota directly through the official desktop app without API keys, proxies, or cookie extraction.

- **Single native binary (~2 MB)** — zero Python, zero Node.js, zero external daemons or SDK bloat.
- **Native macOS Accessibility (`AXUIElement`) FFI** — directly drives `Gemini.app` in **Chat** or **Task** mode without stealing focus or touching the clipboard, with incremental quasi-streaming diffs.
- **Zero-inbound-port Linux / remote support via S3 / Cloudflare R2** — instead of opening ports, SSH, or tunnels into your Mac, remote clients and the macOS worker exchange tiny JSON objects through any private S3-compatible bucket (e.g., Cloudflare R2).
- **Cloudflare R2 $0 Free-Tier friendly** — idle worker polling uses `GET` with `If-None-Match` (`ETag`, Class B, 10M free/mo) instead of `ListObjectsV2` (Class A), keeping idle Class A operations near zero.
- **Works with any ACP v1 client** — T3 Code (`acpRegistry` local command), Zed, JetBrains IDEs, etc.

---

## Architecture

### Local mode (macOS)

```text
ACP Client (T3 Code / Zed / JetBrains)
  ── stdio JSON-RPC 2.0 (ACP v1) ──▶ gemini-desktop-acp --backend local
                                       ── ApplicationServices AXUIElement FFI ──▶ Gemini.app
```

### Remote mode (Linux / another machine → macOS via S3 / Cloudflare R2)

```text
Linux / Remote ACP Client
  ── stdio ACP v1 ──▶ gemini-desktop-acp --backend bucket
                        │ PUT tasks/<id>.req.json + queue/latest.json
                        │ GET tasks/<id>.stream.json & .res.json (Class B)
                        ▼
               Private S3 / Cloudflare R2 Bucket
                        ▲
                        │ Outbound HTTPS only (ZERO inbound ports on Mac!)
                        │ GET queue/latest.json (If-None-Match ETag, Class B)
                        │ PUT tasks/<id>.stream.json & .res.json + status/heartbeat.json
macOS host          gemini-desktop-acp worker
                        ── Native AXUIElement FFI ──▶ Gemini.app
```

---

## Quick Start

### 1. Build & Install (macOS or Linux)

Requires Rust 1.75+ (`cargo`).

```bash
git clone https://github.com/AlexKaiqi/gemini-desktop-acp.git
cd gemini-desktop-acp
bash scripts/install.sh
```

This compiles the release binary and installs it to `~/.local/bin/gemini-desktop-acp`.

### 2. macOS Local Setup

1. Install and sign in to the official Gemini Desktop app:
   ```bash
   brew install --cask google-gemini
   open -a Gemini
   ```
2. Grant macOS Accessibility permission in **System Settings → Privacy & Security → Accessibility** to the host process launching `gemini-desktop-acp` (or to `~/.local/bin/gemini-desktop-acp` when running as a LaunchAgent).
3. Verify readiness:
   ```bash
   gemini-desktop-acp doctor
   ```
4. Register in T3 Code (auto-backs up `~/.t3/userdata/settings.json`):
   ```bash
   bash scripts/install.sh --t3-setup --backend local
   ```

### 3. Remote Setup via S3 / Cloudflare R2 (Linux ↔ macOS, Zero Inbound Ports)

Create `~/.config/gemini-desktop-acp/bucket.conf` (`chmod 600`) on **both** machines:

```ini
# Option A: direct S3/R2 credentials
endpoint = https://<account-id>.r2.cloudflarestorage.com
bucket = my-private-bucket
prefix = gemini-desktop-acp/
region = auto
access_key_id = <YOUR_ACCESS_KEY_ID>
secret_access_key = <YOUR_SECRET_ACCESS_KEY>
```

Or reuse an existing `rclone.conf` section without duplicating keys:

```ini
# Option B: reference an existing rclone.conf section
rclone_config = /path/to/rclone.conf
rclone_remote = my-r2-remote
bucket = my-private-bucket
prefix = gemini-desktop-acp/
```

On **macOS**, start the outbound-only worker (or install as a LaunchAgent):

```bash
# Foreground test:
gemini-desktop-acp worker

# Or install persistent macOS LaunchAgent:
bash scripts/install.sh --install-worker
```

On **Linux**, verify connectivity and register in T3 Code:

```bash
gemini-desktop-acp doctor --backend bucket
bash scripts/install.sh --t3-setup --backend bucket --label "Mac mini"
```

Restart T3 Code and choose **Gemini Desktop** in the model picker:
- **Gemini Desktop · Chat** — fast Q&A & exploration
- **Gemini Desktop · Task** — Gemini Desktop Task mode (with your local folders, MCP servers, and Skills)

---

## Slash Commands (inside ACP chats)

| Command | Description |
|---|---|
| `/health` | Show local or remote macOS worker & `Gemini.app` status |
| `/chats` | List conversations visible in the `Gemini.app` sidebar |
| `/bind <exact-title>` | Bind the current ACP session to an existing `Gemini.app` conversation |
| `/new-chat` | Unbind the current conversation so the next message opens a fresh chat |

---

## Diagnostics CLI

```bash
gemini-desktop-acp --version                     # Binary & tested Gemini.app baseline version
gemini-desktop-acp doctor [--json]               # Health check (includes version_drift)
gemini-desktop-acp check-compat [--json]         # Compare upstream Homebrew Cask release vs baseline
gemini-desktop-acp probe-ax [--json]             # Read-only check of macOS Gemini.app AX UI selectors
gemini-desktop-acp chats [--json]                # List Gemini.app sidebar chats
gemini-desktop-acp send "Explain active inference"  # One-shot CLI test
gemini-desktop-acp dump-ax --depth 12            # Inspect Gemini.app AX tree (macOS)
```

---

## Notes & Boundaries

- Unofficial community tool—not affiliated with or endorsed by Google.
- `session/new` is strictly lazy and never touches `Gemini.app` UI during editor/T3 provider probing.
- Sessions are persisted locally under `~/.local/share/gemini-desktop-acp/sessions/` (`0600`) for ACP `session/load` history replay.
- If `Gemini.app` displays a `Needs attention` confirmation card, the driver pauses and notifies you in the ACP chat rather than auto-approving actions.

## License

[MIT](LICENSE)

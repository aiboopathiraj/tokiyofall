# TokiyoFall

Lightweight, native Rust desktop computer-use agent inspired by OpenAI Skydive / DeskDive / Freefall, engineered to run at **$0 model cost** using **Google Antigravity CLI (`agy`)** and **OpenCode (`opencode`)** as dual free model providers.

## Workspace Crates

- `crates/tokiyofall-core`: TOML config (`config/default.toml`), geometric/UI types, sliding-window visual context manager, SQLite Tier-0 shortcut recipe cache (`rusqlite`), safety policy & JSONL audit logger.
- `crates/tokiyofall-platform`: Cross-platform traits (`PlatformBackend`, `InputGuardHandle`) + macOS implementation (`CoreGraphics` capture + HiDPI scaling, `AXUIElement` tree extraction + `AXSecureTextField` detection, `CGEvent` smooth cursor/click/type/hotkey/scroll, `CGEventTap` physical takeover & double-`Esc` kill switch) + `MockPlatform`.
- `crates/tokiyofall-vision`: 64-bit hybrid `dHash` frame-diff & post-action visual settle monitor, privacy redaction masking, Set-of-Marks (`SoM`) bounding-box renderer, optional 1:1 ROI zoom crop, and WebP/JPEG/PNG encoding.
- `crates/tokiyofall-overlay`: HUD status & highlight controller (`OverlayController`, `TerminalOverlay`).
- `crates/tokiyofall-mcp`: Embedded JSON-RPC 2.0 MCP server (`stdio`) and in-process tool engine (`desktop_observe`, `desktop_run_steps`, `desktop_click`, `desktop_type`, `desktop_hotkey`, `desktop_scroll`, `desktop_wait`, `desktop_open_app`, `desktop_overlay`, `desktop_confirm`).
- `crates/tokiyofall-providers`: Multi-session bidirectional ACP client (`agy acp`, `opencode acp`) with shared warm processes, per-conversation `session/new`, per-session model/effort switching, `mcpServers` injection, `session/request_permission` handling, and `session/cancel`; `agy usage --json` & `stream-json` driver; `opencode serve` HTTP client; stateful 3-tier `ProviderRouter` with per-model cooldown circuit breaker and quota-aware `agy` deprioritization; API-key/Ollama compatibility fallback (`gemini-api`, `groq`, `openrouter`, `opencode`, `anthropic`, local Ollama).
- `crates/tokiyofall-cli`: `tokiyofall` binary (`doctor`, `observe`, `mcp-stdio`, `assistant-stdio`, `acp-smoke`, `run`, `daemon`).
- `apps/macos`: Native macOS Siri-style menu bar & floating orb `.app` host (`TokiyoFallApp.swift` + `ui/index.html` + `build_app.sh`) talking JSON-lines over `assistant-stdio` (portable to Windows/Linux frontends later without rewriting core logic).

## macOS Siri-Style App (`TokiyoFall.app`)

Build the standalone `.app` bundle:

```zsh
bash apps/macos/build_app.sh
open dist/TokiyoFall.app
```

- Press **`Option + Space`** (or click **`TokiyoFall`** in the top menu bar) to toggle the movable/minimizable/expandable floating orb panel.
- **Voice-first dictation (mic icon intentionally hidden):** TokiyoFall listens continuously and transcribes with macOS Speech Recognition. It starts in **Always-On** dictation mode — speak naturally and your words appear in the composer. Smart endpointing sends a finished thought automatically (**`Send: Auto · Smart`** is the default): short commands go out fastest, questions/sentences settle in under a second, and dangling fragments (`"open the"`, `"search for"`) are held as a draft instead of firing early. You can always press **`↵`** or click **↑** to send immediately, or say `"here you go"`. Switch to **Jarvis** (wake word `"Hey Tokyo, …"` / `"Hey Jarvis, …"`), **Manual** (`⌥⇧Space` / orb click), or toggle to `Send: "Here you go"` if you prefer push-to-talk or a spoken trigger. Replies are spoken back when **Speak On** is active. The mic button icon was removed from the UI, but voice listening/sending remains fully active.
- **Conversation Memory + Isolation:** each conversation reuses one warm ACP process with its own logical session and real model selection; idle rotation (3 min) or **＋ New Chat** starts a fresh session on the same warm process. Informational questions skip screen capture/AX/vision tokens and route to the cheap text pool.
- **Resilient Failover:** when `agy` quota is 0%, it is deprioritized (not disabled) and OpenCode takes over; if all ACP slots cool down, TokiyoFall falls back to API endpoints discovered from the environment/`.env` (`GEMINI_API_KEY`, `GROQ_API_KEY`, `OPENCODE_API_KEY`, `OPENROUTER_API_KEY`, `ANTHROPIC_API_KEY`/`ANTHROPIC_BASE_URL`) or a local Ollama server.
- Grant **Microphone** and **Speech Recognition** once when first prompted (needed for voice input). Grant **Screen Recording** and **Accessibility** once when prompted (needed for screen/action tasks). Chat works without them. If status shows **Grant Perms**, click that pill to jump straight to the missing pane in System Settings; once granted, the permission is remembered across rebuilds (the build script signs with a stable local identity stored in `~/Library/Application Support/tokiyofall/signing`).
- For dual failover with OpenCode alongside `agy`, authenticate OpenCode via `opencode auth login`. Finder-launched apps get a minimal `PATH`, so TokiyoFall automatically adds common user tool directories (`~/.local/bin`, `~/.npm-global/bin`, `~/.bun/bin`, `~/.cargo/bin`, `/opt/homebrew/bin`, `/usr/local/bin`) and reads optional `.env` files for API keys.

## Quickstart (Run in Normal Terminal Outside Sandbox)

1. **Grant macOS Permissions** to your terminal app (iTerm / Terminal / WezTerm):
   - *System Settings -> Privacy & Security -> Screen Recording*
   - *System Settings -> Privacy & Security -> Accessibility*
2. **Authenticate Free Providers:**
   - **`agy`:** `agy login` (personal Google account free Starter Quota -> `Gemini Helium` / `Gemini Hydrogen`)
   - **`opencode` (optional second free provider):** install OpenCode v2.x, run `opencode` and `/connect`
3. **Verify Setup:**
   ```bash
   cargo run --release -- doctor
   cargo run --release -- observe --save /tmp/tokiyofall-obs.webp
   cargo run --release -- acp-smoke --provider agy
   ```
4. **Run a Task or Attach to `agy` as an MCP Server:**
   ```bash
   cargo run --release -- run "Open Safari and search for Rust 1.89 release notes"
   # Or expose TokiyoFall directly inside interactive `agy`:
   agy mcp add tokiyofall "$(pwd)/target/release/tokiyofall" mcp-stdio
   ```

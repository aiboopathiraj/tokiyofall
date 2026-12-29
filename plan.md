# TokiyoFall — Open-Source Skydive-Like Desktop Agent (Free `agy` + `opencode` Edition)

> **Vision:** Build **TokiyoFall**, a lightweight, native **Rust** real-time desktop computer-use agent inspired by OpenAI Skydive and open-source Rust alternatives (DeskDive / Freefall), engineered from day one to run **at $0 model cost** using **Google Antigravity CLI (`agy`)** and **OpenCode (`opencode`)** as dual, auto-failing-over free model providers.

---

## 1. Core Design Philosophy & Differentiators

Most Skydive clones require paid API keys (OpenAI / Anthropic / Gemini API billing) or heavy local GPUs (large local VLMs). TokiyoFall is designed around the constraints and strengths of **free hosted agentic CLIs/gateways**:

1. **Zero-Cost Dual Provider Architecture (`agy` + `opencode`)**
   - **`agy` (Google Antigravity CLI):** Uses your authenticated personal Google account (**Free / Antigravity Starter Quota** via `agy login`), unlocking **Gemini Helium** (default, natively multimodal, >40% fewer output tokens) and **Gemini Hydrogen** (fallback) without needing a paid `GEMINI_API_KEY`.
     - *Important architectural distinction:* The `google-antigravity` Python SDK requires `GEMINI_API_KEY` (AI Studio) or Vertex AI or local models; driving the **`agy` CLI** directly (`agy acp` / `stream-json`) is what unlocks your free Antigravity Starter Quota.
   - **`opencode` (OpenCode CLI / Console):** Uses OpenCode's curated **free-tier models** (e.g., multimodal vision models such as `opencode/hy4-flash-free`, `opencode/mimo-v2.6-flash-free`, `opencode/nemotron-3.5-super-vl-free`, and fast coding/reasoning models such as `opencode/deepseek-v4.1-flash-free`, `opencode/big-pickle` — dynamically discovered at runtime via `opencode` since free-tier catalogs rotate).
   - **Local Fallback (Optional Tier 3):** Ollama / LM Studio (via OpenCode provider config or OpenAI-compatible adapter) if both cloud free quotas are exhausted.

2. **Near-Skydive Speed on Free Limits (3-Tier Reflex + Macro Engine)**
   - Paid Skydive streams live H.264 video + audio into a single full-duplex model. To achieve the **closest possible perceived speed and responsiveness** on turn-based free `agy` and `opencode` quotas, TokiyoFall eliminates unnecessary LLM round-trips:
     - **Always-Hot Ring Buffer (`0 ms` capture startup):** `ScreenCaptureKit` continuously feeds an in-memory frame ring buffer locally (`0` tokens until needed).
     - **Warm Persistent Provider Processes (`0 ms` CLI cold start):** Keeps `agy acp` and `opencode serve` / `opencode acp` pre-initialized in the background.
     - **Tier 0 Local Reflex + Tier 1 Fast Actor + Tier 2 Deep Planner:** Resolves predictable app launches, shortcuts, and post-action verification locally in Rust (`<20 ms`, `0` tokens), batches 2–5 UI steps per LLM turn (`desktop_run_steps`), and reserves high-effort thinking for recovery or complex multi-app plans.
     - **Adaptive WebP + ROI Zoom + AX-Delta Mode:** Sends fast `35–70 KB` WebP frames (plus optional `512×512` 1:1 ROI crops for tiny targets) and drops images completely (`AXTree`-only) on repetitive form/menu turns.

3. **Hybrid Vision + Accessibility Tree (`AXTree`) Grounding**
   - Captures **both** a downscaled screenshot (`1280×800` / logical coords mapped to HiDPI backing scale) **and** a compact Accessibility Tree (`[e14] AXButton "Send" @(712, 540)`).
   - Gives vision models (`Gemini Helium`, `hy4-flash-free`, `mimo-v2.6-flash-free`) pixel-accurate coordinates *and* allows text-only free OpenCode models (`deepseek-v4.1-flash-free`, `big-pickle`) to still navigate desktop apps via AX elements + OCR!

4. **Physical-Priority Safety & Privacy Redaction**
   - Native input listener instantly yields control (<15ms) if the human moves the physical mouse or presses a key.
   - Double-`Esc` emergency kill switch immediately calls ACP `session/cancel` and halts input injection.
   - Pre-capture/pre-send **Secure Field Masking** blacks out password fields (`AXSecureTextField`) and user-blocked apps (password managers, banking tabs) *before* frames leave the machine (critical because some stealth free models may log prompts).

---

## 2. High-Level System Architecture

```text
┌───────────────────────────────────────────────────────────────────────────┐
│                         TokiyoFall Native App / Daemon                    │
│                                                                           │
│  ┌──────────────────┐   ┌──────────────────┐   ┌───────────────────────┐  │
│  │  Floating Pill   │   │ Click-Through    │   │  Safety & Input Gate  │  │
│  │  Command Bar/HUD │   │ Transparent HUD  │   │  (Physical Takeover,  │  │
│  │  (Text + Voice)  │   │ (Reticles/Boxes) │   │   Double-Esc, Confirm)│  │
│  └────────┬─────────┘   └────────▲─────────┘   └───────────▲───────────┘  │
│           │                      │                         │              │
│  ┌────────▼──────────────────────┴─────────────────────────┴───────────┐  │
│  │                    TokiyoFall Orchestrator Core                     │  │
│  │  • Tier-0 Local Reflex (Recipe Cache, OS Fast-Paths, AX Verifier)   │  │
│  │  • Speculative Pre-Warm + Macro Batch Executor (`desktop_run_steps`)│  │
│  │  • Sliding-Window Context (1–2 frames) + Quota-Aware Router         │  │
│  └────────┬──────────────▲──────────────▲──────────────────▲───────────┘  │
│           │              │              │                  │              │
│  ┌────────▼───────┐ ┌────┴──────┐ ┌─────┴───────────┐ ┌────┴──────────┐  │
│  │ Ring-Buffer    │ │ OS AX Tree│ │ Input Injector  │ │ Local MCP     │  │
│  │ Capture & Mask │ │ & SoM +   │ │ (CGEvent/enigo  │ │ Server (stdio │  │
│  │ (SCKit / xcap) │ │ ROI Crop  │ │  + Batch Guard) │ │  / Unix IPC)  │  │
│  └────────────────┘ └───────────┘ └─────────────────┘ └────▲──────────┘  │
└────────────────────────────────────────────────────────────┼─────────────┘
                                                             │
           ┌─────────────────────────────────────────────────┴──┐
           │  Warm Unified Provider Bus (ACP / HTTP / NDJSON)   │
           ▼                                                    ▼
┌──────────────────────────────┐                 ┌──────────────────────────┐
│  Provider A: Google `agy`    │                 │  Provider B: `opencode`  │
│  • `agy acp` (primary)       │                 │  • `opencode acp` (prim) │
│  • `agy -p --input-format    │                 │  • `opencode serve` HTTP │
│     stream-json` (fallback)  │                 │  • `opencode run --format│
│  • `agy usage --json` probe  │                 │     json` / Zen API      │
│  • Models: Gemini Helium,    │                 │  • Models: *-free vision │
│    Gemini Hydrogen (Free)    │                 │    & reasoning models    │
└──────────────────────────────┘                 └──────────────────────────┘
```

---

## 3. Provider Integration Blueprint (`agy` & `opencode`)

### 3.1 Common Ground: Agent Client Protocol (ACP)
Both `agy` (`agy acp`) and `opencode` (`opencode acp`) implement the **Agent Client Protocol (ACP)** over newline-delimited JSON-RPC 2.0 on `stdin`/`stdout`, with native **`mcpServers`** support in `session/new`!

This gives TokiyoFall a **single, clean Rust protocol driver** (`agent-client-protocol` crate) for both free providers:
1. Spawn `agy acp` or `opencode acp` as a supervised child process.
2. Send `initialize` -> inspect `agentCapabilities.promptCapabilities.image` (to verify whether the active agent/model supports direct `ContentBlock::Image` in `session/prompt`).
3. Send `session/new` passing `mcpServers: [{ name: "tokiyofall", command: "<self-exe>", args: ["mcp-stdio", "--ipc", "<socket>"] }]`.
4. TokiyoFall's embedded MCP server (`rmcp`) exposes desktop eyes & hands as MCP tools.
5. Stream real-time thoughts, tool calls, and text via ACP `session/update` notifications to the HUD.
6. On user interruption / double-`Esc`, send `session/cancel` over JSON-RPC immediately.

### 3.2 `agy` Provider Adapter Details
- **Authentication:** Relies on existing user CLI login (`agy login` via Personal Google Account Free / Starter Quota). Startup check runs `agy usage --json` to read remaining quota windows before picking `agy`.
- **Recommended Models:**
  - `Gemini Helium` (default free executor: multimodal, fast, token-efficient).
  - `Gemini Hydrogen` (fallback free model).
- **Modes:**
  - **ACP Mode (Primary):** `agy acp` (with `--sandbox` optional for shell isolation, and permission requests intercepted by TokiyoFall's ACP client handler so **TokiyoFall** owns the confirmation modal rather than hanging in CLI stdin!).
  - **Headless NDJSON Mode (Fallback):** `agy -p --input-format stream-json --output-format stream-json --model <model>` for stateless/single-turn visual analysis or structured JSON outputs (`--json-schema`).
- **MCP Registration:** Either pass `tokiyofall` dynamically inside ACP `session/new` `mcpServers`, or install globally via `agy mcp add tokiyofall <path-to-tokiyofall> mcp-stdio` so users can also drive their desktop straight from an interactive `agy` terminal session!

### 3.3 `opencode` Provider Adapter Details
- **Authentication:** Uses user's `opencode` CLI `/connect` session (or `OPENCODE_API_KEY` / Console bearer token for direct inference).
- **Model Selection Strategy (Dynamic Discovery):**
  - Query `opencode` available models at startup and classify them into capability buckets:
    - **Vision-Capable Free Models:** e.g., `opencode/hy4-flash-free` (1M ctx, zero data retention), `opencode/mimo-v2.6-flash-free`, `opencode/nemotron-3.5-super-vl-free` (adjust automatically to current OpenCode Console free lineup).
    - **Text/Reasoning Free Models (AX-Tree-Only Mode):** e.g., `opencode/deepseek-v4.1-flash-free`, `opencode/big-pickle`.
  - **Privacy Preference Setting:** Default to **zero-data-retention** free models (`deepseek-v4.1-flash-free`, `hy4-flash-free`) over logging/stealth models unless user opts in.
- **Transports:**
  - **ACP Mode (Primary):** `opencode --print-logs acp` (keeps `stdout` strictly JSON-RPC, logs to `stderr`).
  - **Local Server Mode (`opencode serve`):** Connect to `http://127.0.0.1:4096` REST (`/session`, `/session/:id/message`) + SSE (`/event`) for persistent background multi-session execution without cold-starting Node/CLI per turn.
  - **Direct OpenAI-Compatible Fast Path:** For pure single-step GUI grounding (screenshot + AX tree -> JSON action `{ action, x, y, text }`) without coding-agent prompt overhead, call `https://opencode.ai/inference/openai/v1/chat/completions` directly for minimal latency.

### 3.4 Quota-Aware Router, Per-Model Rotation & Performance Parity Engine
Because free tiers enforce **weekly limits (`agy`)** and **per-model rolling limits (`opencode` -> `FreeUsageLimitError`)**, TokiyoFall pairs a stateful `ProviderRouter` with a **3-tier speed strategy**:

1. **Warm Process Pool & Speculative Pre-Encode:**
   - Daemon keeps `agy acp` and `opencode serve` / `opencode acp` pre-spawned and initialized in the background (removing 0.5–1.5s cold-start latency).
   - The moment user voice/hotkey input begins, TokiyoFall speculatively grabs the latest ring-buffer frame and `AXUIElement` tree in parallel so the first request fires in `<25 ms` on submit.
2. **3-Tier Reflex & Effort Scaling (Latency + Quota Multiplier):**
   - **Tier 0 — Local Rust Reflex (`<20 ms`, `0` tokens):**
     - **OS Fast-Paths:** Launch apps (`open -a`), raise windows (`AXUIElement`), open URLs, or delegate browser DOM actions to existing MCP servers (like `ego-browser`) instead of wasting vision turns on Spotlight or raw page scrolling.
     - **Recipe & Shortcut Memory:** Cache verified app shortcuts/workflows locally (e.g., `Cmd+L`, `Cmd+Shift+G`) and verify post-action state via `AXUIElement` focus/title + `dHash` before calling the cloud model.
   - **Tier 1 — Fast Actor (`Low` Effort / Direct Fast Path):**
     - Routine UI steps route to `agy` (`Gemini Helium` at low effort) or direct `opencode serve` / OpenCode Console fast-path JSON action mode (`screenshot + AXTree -> structured JSON batch`), avoiding verbose chain-of-thought overhead.
   - **Tier 2 — Deep Planner (`High` Effort / Recovery):**
     - Escalates to high-effort `Gemini Helium` / `Gemini Hydrogen` only for complex multi-app planning or when 2 consecutive local/Tier-1 verifications fail.
3. **Per-Model OpenCode Rotation Ring + Hybrid Split:**
   - OpenCode enforces `FreeUsageLimitError` **per model bucket**, so TokiyoFall rotates across a prioritized pool instead of stalling on one model:
     - *Vision Pool:* `agy:gemini-helium` -> `opencode:hy4-flash-free` -> `opencode:mimo-v2.6-flash-free` -> `opencode:nemotron-3.5-super-vl-free` -> `agy:gemini-hydrogen`
     - *AX-Only / Text Pool:* `opencode:deepseek-v4.1-flash-free` -> `opencode:big-pickle` -> `agy:gemini-helium`
   - **Per-Model Cooldown Circuit Breaker:** On HTTP `429` / `FreeUsageLimitError`, mark only that specific model in cooldown and fail over in `<100 ms` to the next warm slot.
   - **Hybrid Split (Default):** Run multimodal grounding on `agy` (`Gemini Helium`) + OpenCode vision-free models, while offloading pure text planning, shell synthesis, and AX-delta turns to `opencode` text-free models.
4. **Seamless Mid-Task Failover & Sliding-Window Compaction:**
   - Checkpoints `[User Goal, Compact Step Log, Active Window Metadata, Fresh Screenshot + AXTree]` so failover to the backup provider resumes mid-task seamlessly.
   - Keeps **only 1–2 recent screenshots** in active context and rolls over / compacts ACP sessions every `15–20` visual turns (`session/new` with compressed state summary) to prevent payload bloat from slowing down free endpoints.

---

## 4. Desktop Perception, Overlay & Control Engine (Rust)

### 4.1 Always-Hot Ring Buffer Capture, Adaptive Payload & Coordinate Mapping
- **macOS (Tier-1 Primary Target):**
  - **Dual Capture Backend (`CoreGraphics` + `ScreenCaptureKit`):** Uses `CGDisplayCreateImage` / `CGWindowListCreateImage` for universal macOS 12+ compatibility (including macOS 12.7.6 Monterey) and upgrades to zero-copy `ScreenCaptureKit` streaming on macOS 13/14+ where supported. Maintains a lightweight local ring buffer (`0` network calls while idle) so the latest frame is **already in RAM** when any step finishes or user input triggers.
  - **Self-Exclusion:** Exclude TokiyoFall's own overlay `NSWindow` (`CGWindowID` exclusion in `SCContentFilter`) so reticles and highlights never pollute screenshots.
  - **Adaptive Payload Sizing (Faster Upload + Faster VLM Latency):**
    - Overview frame: downscale to `1024×640` or `1280×800` WebP (quality ~72, ~35–70 KB — 5×–10× smaller than raw PNG).
    - Precision ROI Zoom: when targeting tiny controls, attach a crisp **1:1 `512×512` ROI crop** around the active window/cursor instead of inflating the whole display.
  - **Coordinate Normalization:** Map logical display points `(0..logical_w, 0..logical_h)` <-> capture image pixels `(0..img_w, 0..img_h)` <-> Retina backing scale (`2.0x`), eliminating HiDPI click-offset bugs.
- **Cross-Platform Trait (`ScreenCapturer`):**
  - **`xcap`** crate fallback for Windows and Linux (X11 / Wayland portal).

### 4.2 Accessibility Tree (`AXTree`) + Set-of-Marks (SoM) Annotator
- **macOS:** `NSAccessibility` / `AXUIElement` bindings to extract focused window bounds and interactive elements (`AXButton`, `AXTextField`, `AXLink`, `AXMenuItem`, `AXCheckBox`) with labels, roles, states, and screen rects.
- **Windows / Linux (Phase 4):** `uiautomation` (Windows) and `atspi` (Linux).
- **Set-of-Marks (SoM) Image Preprocessing:**
  - Before sending a frame to a vision model, optionally draw clean, numbered translucent tags (`[1]`, `[2]`, ...) onto interactive AX bounding boxes in an offscreen RGBA buffer (`image` + `ab_glyph` / `tiny-skia`), and pass the legend:
    `[1] Button "Compose" @(120, 88) | [2] TextField "To" @(410, 180)`.
  - Result: Free vision models hit buttons with near-100% accuracy via either element ID (`click_element(1)`) or coordinates (`click_at(120, 88)`), and text-only OpenCode models can click via `click_element(1)` alone!

### 4.3 Local Delta-Gating & Settle Engine
- Maintain a 64-bit perceptual hash (`dHash`) + grid block diff on incoming `ScreenCaptureKit` frames in Rust:
  - **After an action (`click`, `type`, `press_key`):** Poll local frames every 50ms up to 1.5s; fire the next LLM turn only once frames stabilize (animations/page loads settled) OR immediately if an interactive dialog appears.
  - **Idle watch mode:** Don't invoke the LLM at all when screen diff < threshold.

### 4.4 Input Injection (`InputDriver`)
- **macOS:** `core-graphics` `CGEvent` (smooth Bezier cursor easing for human-observable movement, configurable speed: `slow | normal | fast`, click, double-click, right-click, drag, scroll, Unicode typing, hotkey chords).
- **Cross-platform:** `enigo` crate behind `InputDriver` trait.

### 4.5 Native Click-Through Overlay & Floating HUD
- **Transparent Overlay Window:**
  - Built with `winit`/`tao` + `wgpu`/`egui` (or native macOS `NSWindow` via `objc2` with `NSWindowCollectionBehaviorCanJoinAllSpaces`, `setIgnoresMouseEvents(true)`, `NSFloatingWindowLevel`).
  - Renders: smooth target reticle before clicks, pulsing click ripple, highlighted target bounding box, brief floating action caption (`"Clicking 'Export CSV'..."`), and paused/human-takeover banner.
- **Floating Command Pill (Interactive):**
  - Global hotkey (`Cmd+Shift+Space` default) opens compact prompt bar + live provider/quota badge (`agy: Helium [84%] | opencode: hy4-flash-free [OK]`), pause/resume button, and step-by-step live transcript drawer.

---

## 5. Embedded MCP Tool Surface (`tokiyofall-mcp`)

Exposing desktop control as clean, composable MCP tools (via `rmcp` over `stdio` or local Unix socket/HTTP IPC to the daemon) means **both** TokiyoFall's orchestrator *and* external coding sessions (`agy`, `opencode`) get identical capabilities:

| MCP Tool | Arguments | Return / Behavior |
| :--- | :--- | :--- |
| `desktop_observe` | `{ include_image: bool, include_ax: bool, som_marks: bool, roi?: Rect }` | Returns latest redacted WebP screenshot (plus optional 1:1 ROI crop) + structured AX elements + active app/window title + display logical size. Supports `include_image: false` for fast AX-delta turns. |
| `desktop_run_steps` | `{ steps: Step[], stop_on_window_change?: bool }` | **Batch macro tool:** executes a short deterministic sequence (`click`, `type`, `hotkey`, `scroll`, `wait_settle`) atomically in Rust with mid-batch safety/focus abort—cutting LLM round-trips by 2–4×. |
| `desktop_click` | `{ target: { element_id?: u32, x?: f32, y?: f32 }, button?: "left"\|"right", count?: 1\|2 }` | Smoothly moves cursor (unless instant), highlights target on HUD, clicks, waits for visual settle, returns delta summary. |
| `desktop_type` | `{ text: string, element_id?: u32, submit?: bool }` | Optionally focuses element, types safely, optionally presses Return. |
| `desktop_hotkey` | `{ keys: string[] }` | Executes chord (e.g., `["cmd", "l"]`, `["cmd", "shift", "p"]`). |
| `desktop_scroll` | `{ x: f32, y: f32, dx: f32, dy: f32 }` | Smooth scroll at coordinate. |
| `desktop_wait` | `{ ms?: u32, wait_for_change?: bool, timeout_ms?: u32 }` | Waits locally using frame diff without burning LLM tokens. |
| `desktop_overlay` | `{ rect: Rect, label: string, duration_ms: u32 }` | Draws temporary user-facing annotation/guidance box on screen. |
| `desktop_confirm` | `{ action_summary: string, risk_level: "medium"\|"high" }` | Forces local Rust HUD confirmation modal; blocks until user approves or denies. |

> **Optional Integration with Existing Workspace Tools:** Because TokiyoFall speaks MCP, it can also plug into existing MCP servers in this workspace (e.g., `ego-browser` / `mcp_server/server.py`) so web-heavy steps can use fast DOM tools instead of pixel clicking when available.

---

## 6. Safety, Guardrails & Privacy Architecture

1. **Physical Input Preemption (`InputGuard`)**
   - Global event monitor (`CGEventTap` on macOS / `rdev` cross-platform) tags TokiyoFall's own synthetic events via `CGEventSourceUserData` magic marker.
   - Any **untagged** (human) mouse delta > `12px` or keyboard press immediately transitions state machine from `Running` -> `PausedByUser` within <15ms.
2. **Emergency Stop**
   - Double-`Esc` within 600ms (or `Cmd+Shift+Esc`) aborts any in-flight typing/dragging, sends ACP `session/cancel`, and clears pending action queue.
3. **Pre-Send Privacy Redaction**
   - Automatically masks rectangles of:
     - Focused or visible `AXSecureTextField` (password boxes).
     - Blacklisted apps by bundle ID (`com.1password.*`, `com.bitwarden.*`, `com.apple.keychainaccess`, etc.).
     - Configurable sensitive regex overlays / private screen regions.
4. **Local Policy & Confirmation Gate (Enforced in Rust, NOT in LLM Prompt)**
   - Actions matching risky patterns (terminal/shell execution, `rm`, `sudo`, file deletion, payment/checkout buttons, sending emails/Slack messages, system settings changes) **must** trigger a local HUD `Allow Once / Deny` prompt before `InputDriver` executes them.
5. **Audit Log**
   - Local append-only JSONL trace (`~/.local/share/tokiyofall/sessions/<id>/events.jsonl`) storing timestamps, provider used, action coordinates, and confirmation decisions (screenshots NOT persisted unless debug recording is explicitly enabled).

---

## 7. Near-Full-Duplex Voice Steering Layer (100% Free/Local)

OpenAI Skydive stands out for live voice steering (*"Wait, click the second one instead"*). TokiyoFall approximates full-duplex responsiveness locally in Phase 3 without paid realtime audio APIs:
- **Always-On VAD + Push-to-Talk:** `cpal` audio capture + lightweight Silero VAD (`ort` crate) monitoring mic energy continuously.
- **Streaming Partial Local STT:** `whisper-rs` (`whisper.cpp` with Metal acceleration on macOS, `tiny.en` / `base.en`) transcribing rolling 250ms audio chunks.
- **Eager Interrupt + Parallel Capture:** The instant VAD detects user speech while TokiyoFall is running:
  1. Immediately pause queued `CGEvent` actions in Rust (`<15 ms`).
  2. Fire ACP `session/cancel` without waiting for the user to finish speaking.
  3. Grab the fresh post-pause frame + `AXTree` *in parallel* while Whisper finishes transcribing, so the steering turn dispatches immediately on end-of-speech (`~150–250 ms` local overhead).
- **Optional Local TTS:** `say` / `AVSpeechSynthesizer` (macOS) or Piper TTS for brief spoken confirmations when hands-free.

---

## 8. Proposed Cargo Workspace Layout

```text
tokiyofall/
├── plan.md
├── Cargo.toml                        # Workspace manifest
├── config/
│   └── default.toml                  # Provider priorities, privacy blocklist, hotkeys
└── crates/
    ├── tokiyofall-core/              # Config, state machine, safety policy, sliding-window context
    ├── tokiyofall-platform/          # OS traits + macOS ScreenCaptureKit, AXUIElement, CGEvent, CGEventTap
    ├── tokiyofall-vision/            # Frame diff/settle gate, SoM bounding-box renderer, privacy masking, WebP/JPEG encoder
    ├── tokiyofall-mcp/               # Embedded `rmcp` MCP server (stdio + Unix socket bridge to daemon)
    ├── tokiyofall-providers/         # Unified ACP client (`agy acp`, `opencode acp`), `agy usage`, `opencode serve`, router & failover
    ├── tokiyofall-overlay/           # Click-through transparent HUD + floating command pill (`tao`/`winit` + `egui` or `objc2`)
    ├── tokiyofall-voice/             # Optional local Whisper STT + Silero VAD + macOS TTS
    └── tokiyofall-cli/               # Binary entry: `tokiyofall daemon`, `tokiyofall run`, `tokiyofall mcp-stdio`, `tokiyofall doctor`
```

### Key Rust Crates (Verify Exact Versions on `crates.io` at Init)
- **Async & IPC:** `tokio`, `serde`, `serde_json`, `tracing`, `anyhow`, `thiserror`, `reqwest`
- **Protocols:** `agent-client-protocol` (ACP client), `rmcp` (official Rust MCP SDK)
- **macOS Native Capture & Input:** `screencapturekit` (or `objc2-screen-capture-kit`), `core-graphics`, `core-foundation`, `objc2`, `objc2-app-kit`, `xcap` (cross-platform), `enigo` (cross-platform input)
- **Image / SoM / Diff:** `image`, `fast_image_resize`, `ab_glyph`, `tiny-skia`
- **Overlay / UI:** `winit` / `tao`, `egui` / `eframe` (or native `objc2` `NSWindow`), `global-hotkey`
- **Voice (Phase 3):** `cpal`, `whisper-rs`, `ort`

---

## 9. Phased Implementation Roadmap

### Phase 0 — Environment & Protocol Spike (Days 1–2)
- Initialize Cargo workspace inside `tokiyofall/` and build `tokiyofall doctor`:
  - Check macOS **Screen Recording** & **Accessibility** permissions.
  - Check `agy --version`, `agy usage --json`, `agy acp` handshake (`initialize` + capabilities).
  - Check `opencode --version`, available free models, and `opencode acp` handshake.
- Build a minimal Rust ACP smoke test that sends a prompt + image / calls a dummy `rmcp` tool against both `agy acp` and `opencode acp` to confirm exact capability flags (`promptCapabilities.image`, permission request payloads, cancellation latency).

### Phase 1 — Eyes, Hands & Local MCP Server (Days 3–6)
- Implement `tokiyofall-platform` (macOS):
  - `ScreenCaptureKit` single-frame & streaming capture with `SCContentFilter` self-exclusion.
  - HiDPI coordinate normalization (`logical <-> pixel`).
  - `AXUIElement` tree extractor for frontmost window (interactive controls + rects + `AXSecureTextField` mask rects).
  - `CGEvent` smooth mouse move, click, type, hotkey.
- Implement `tokiyofall-vision`:
  - `dHash` frame-diff + post-action settle detector.
  - Privacy redaction black-box pass + optional SoM numbered tags + fast JPEG/WebP compression.
- Implement `tokiyofall-mcp` (`rmcp` stdio + daemon IPC) and test driving desktop manually from `agy` / `opencode` via `mcpServers`.

### Phase 2 — Dual Free Provider Router & Orchestrator Loop (Days 7–10)
- Implement `tokiyofall-providers`:
  - `AgyAcpDriver` (`agy acp`, quota polling via `agy usage --json`, `stream-json` fallback).
  - `OpenCodeDriver` (`opencode acp` primary, `opencode serve` / OpenCode Console REST fast-path, automatic model capability classification: vision-free vs text-only-free).
  - `ProviderRouter`: priority config (`hybrid | agy-first | opencode-first`), automatic quota/rate-limit detection (`FreeUsageLimitError` / `429` / exhausted bucket), and seamless mid-task context handoff.
- Implement `tokiyofall-core` execution loop:
  - Sliding-window screenshot compaction (max 1–2 recent images + compact action log + automatic session rollover).
  - Risky-action classifier + blocking confirmation hook.

### Phase 3 — Safety Guardrails, Transparent Overlay HUD & Voice (Days 11–15)
- Implement `InputGuard` (`CGEventTap` physical mouse/keyboard preemption + double-`Esc` instant `session/cancel`).
- Implement `tokiyofall-overlay`:
  - Click-through `NSWindow` excluded from capture (click ripples, target reticle, action caption).
  - Global-hotkey floating command pill (`Cmd+Shift+Space`) showing live provider, remaining quota indicator, step feed, Pause/Stop, and Approve/Deny prompt.
- *(Optional)* Add `tokiyofall-voice` (local Metal `whisper-rs` push-to-talk / Silero VAD interruption).

### Phase 4 — Cross-Platform Parity & Benchmarks (Days 16+)
- Wire Linux (`xcap` / PipeWire + `atspi` + `enigo` / `rdev`) and Windows (`windows-capture` + `uiautomation` + `SendInput`) behind `tokiyofall-platform` traits.
- Build local evaluation harness (10–15 deterministic desktop micro-tasks: Finder/Explorer navigation, browser search/copy, text editor macro, calculator/form fill) measuring against target latency budgets:
  - **Local frame grab + `dHash` + `AXTree` snapshot:** `< 20 ms`
  - **Physical takeover / double-`Esc` cancel:** `< 15 ms`
  - **Speculative pre-warmed dispatch overhead:** `< 50 ms`
  - **Batch macro efficiency (`desktop_run_steps`):** `2.5×–4×` fewer LLM turns vs. single-action screenshot loops
  - **Effective macro step cadence:** target `~0.8–2.2s` per multi-action batch on warm `agy` / `opencode` endpoints
  - **Zero-drop failover recovery:** `< 100 ms` circuit-breaker switch on `FreeUsageLimitError` / `429`.

---

## 10. Key Technical Risks & Mitigations

| Risk | Why It Matters for `agy` / `opencode` | Mitigation in TokiyoFall |
| :--- | :--- | :--- |
| **Free quota exhaustion mid-task** | `agy` Free has weekly limits; `opencode` free models have per-model rolling limits (`FreeUsageLimitError`). | Local Tier-0 reflex + OS fast-paths, compound `desktop_run_steps` batching, delta-gating, sliding-window compaction, and per-model rotation ring (`<100 ms` circuit breaker). |
| **OpenCode anonymous/VPN 429 blocks** | Shared VPN/proxy IPs or rapid unpaced traffic can trigger `FreeUsageLimitError` immediately. | `tokiyofall doctor` checks `opencode >= v2.x` & warns on VPN/proxy routes; daemon paces bursts via local settle-gating and spreads load with `agy` (`Gemini Helium`). |
| **Some free OpenCode models lack vision** | Text-only coding models (`deepseek-v4.1-flash-free`, `big-pickle`) reject `image` blocks. | Capability probe at startup; text-only models automatically receive structured AXTree + OCR text representation (`desktop_observe(include_image=false)`). |
| **HiDPI / Retina coordinate mismatch** | macOS displays report logical points (`1440×900`) while screenshots are `2880×1800`. | Single canonical **logical point coordinate system** across AXTree, SoM overlay, `CGEvent`, and tool schemas; rescale inbound screenshots cleanly to `1:1` logical pixels. |
| **Prompt/screenshot data retention on free stealth models** | Some stealth free models log inputs for training. | Default to zero-retention models (`hy4-flash-free`, `deepseek-v4.1-flash-free`, personal `agy` account), plus mandatory local pre-send black-box masking on `AXSecureTextField` and blocklisted apps. |
| **Agent sees its own overlay reticle** | Overlay rectangles confuse next frame's vision model. | Exclude overlay window via `ScreenCaptureKit` `SCContentFilter` (`excludingWindows`) and auto-fade reticles before capture. |
| **ACP permission deadlock** | `agy acp` / `opencode acp` may emit `session/request_permission` waiting for client approval. | TokiyoFall ACP client handles `session/request_permission` deterministically: auto-approve `tokiyofall_*` read/observe tools, and route risky OS/shell tools through the local HUD confirmation gate. |

---

## 11. First-Run User Experience Target

```bash
# 1. Verify macOS permissions, `agy`, and `opencode` free access
tokiyofall doctor

# 2. Run a desktop task using free providers with automatic failover
tokiyofall run "Open Safari, find the Rust 1.89 release notes, and summarize 3 highlights into Notes"

# 3. Or launch background daemon + global hotkey pill (Cmd+Shift+Space)
tokiyofall daemon

# 4. Or expose TokiyoFall directly to an interactive agy / opencode session
agy mcp add tokiyofall tokiyofall mcp-stdio
```

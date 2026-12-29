# Changelog

All notable changes to **TokiyoFall** (`v0.1.0`) are documented in this file.

## [Unreleased]

### Added
- **`tokiyofall desktop` Cross-Platform Mode & HTTP/SSE Server** ([desktop.rs](crates/tokiyofall-cli/src/desktop.rs), [main.rs](crates/tokiyofall-cli/src/main.rs)):
  - Added the `desktop` CLI subcommand (`--port`, `--no-browser`) powered by `run_desktop_server`.
  - Serves the embedded HUD UI (`GET /`), health metadata (`GET /api/health`), real-time Server-Sent Events (`GET /api/events`), JSON action dispatch (`POST /api/action`), and 16 kHz WAV upload transcription (`POST /api/transcribe` via `transcribe_wav_file` + fallback), and auto-launches Microsoft Edge or Chrome in frameless `--app=` window mode.
- **Native Windows 10/11 Platform Backend** ([windows.rs](crates/tokiyofall-platform/src/windows.rs), [windows_support.rs](crates/tokiyofall-platform/src/windows_support.rs), [lib.rs](crates/tokiyofall-platform/src/lib.rs)):
  - Added `WindowsPlatform` and `WindowsInputGuard` using Win32 APIs: `SetProcessDPIAware`, GDI `BitBlt` / `CreateDIBSection` desktop capture, `GetForegroundWindow` + `QueryFullProcessImageNameW` active window detection, PowerShell `UIAutomationClient` accessibility tree extraction, `SendInput` mouse/Unicode typing/hotkey/scroll control, `cmd /C start` launcher, and Double-`Esc` / physical mouse takeover polling.
  - Added `parse_uia_elements_json`, `win32_vk_for_key` (mapping `cmd` modifiers plus navigation and media keys), and `normalize_windows_app_target`.
- **Native Windows Tray, Hotkey & Click-Through Overlay Host** ([TokiyoFallWin.cs](apps/windows/TokiyoFallWin.cs), [build_app.ps1](apps/windows/build_app.ps1), [README.md](README.md)):
  - Added a zero-NuGet C# 5 / .NET Framework 4.x tray host with `Alt+Space` (open HUD) and `Alt+Shift+Space` (stop active tasks) global hotkeys, a click-through transparent `OverlayForm` rendering cyan target highlights and click ripples over `/api/events` SSE frames, and Edge/Chrome `--app` launch.
  - Added PowerShell bundle script `apps\windows\build_app.ps1` assembling `dist\TokiyoFall-Windows\`.
- **Cross-Platform RAM Monitoring, Tier-0 Actions & Windows Confirmations** ([ram.rs](crates/tokiyofall-core/src/ram.rs), [tier0.rs](crates/tokiyofall-cli/src/tier0.rs), [main.rs](crates/tokiyofall-cli/src/main.rs)):
  - Added `RamSnapshot` with Windows `sample_windows_ram` (`GlobalMemoryStatusEx`) alongside macOS sampling.
  - Updated Tier-0 instant actions for Windows/Linux (`chrono` date/time formatting without MSVC `%-d` incompatibilities, `primary_mod()`, `open_system_url()`, Windows volume hotkeys, and Linux `pactl`).
  - Added native Windows `MessageBoxW` confirmation dialogs inside `MacDialogConfirm`.
- **Windows Provider CLI Shim Support** ([lib.rs](crates/tokiyofall-providers/src/lib.rs), [acp.rs](crates/tokiyofall-providers/src/acp.rs), [agy.rs](crates/tokiyofall-providers/src/agy.rs), [opencode.rs](crates/tokiyofall-providers/src/opencode.rs), [compat.rs](crates/tokiyofall-providers/src/compat.rs)):
  - Added `resolve_cmd_shim_in_dirs` and `provider_command` to launch npm-installed `.cmd`/`.bat` shims (`agy.cmd`, `opencode.cmd`) with `CREATE_NO_WINDOW`.
  - Updated `augment_path_env()` to use `std::env::split_paths` and search `%APPDATA%\npm`, `%LOCALAPPDATA%\Programs\OpenCode`, and `%LOCALAPPDATA%\Programs\agy`.

### Changed
- **Cross-Platform Assistant Hub & TCP Loopback UI Bridge** ([assistant.rs](crates/tokiyofall-cli/src/assistant.rs)):
  - Extracted shared `AssistantHub` powering both `assistant-stdio` and `desktop`, keeping one persistent ACP session per provider and dynamic RAM-governed parallel concurrency (`TaskGovernor`).
  - Replaced Unix-only bridge assumptions with Unix sockets on Unix and `tcp:127.0.0.1:<port>` loopback on non-Unix platforms.
- **Shared HUD Frontend (`Desktop` Bridge + Accessibility + Web Voice)** ([index.html](apps/macos/ui/index.html)):
  - Added Desktop mode (`isDesktopMode`) over `EventSource("/api/events")`, `POST /api/action`, `SpeechRecognition` / `webkitSpeechRecognition` + WebAudio 16 kHz WAV `/api/transcribe` fallback, and `speechSynthesis`, leaving the native macOS `WKWebView` bridge path untouched.
  - Added keyboard activation (`Enter` / `Space` + `role="button"`) on `#orb`, `role="dialog"` + focus shift on `#confirmCard`, and explicit `aria-label` on `#promptInput`.
- **macOS Native Voice & Whisper Noise Filtering** ([TokiyoFallApp.swift](apps/macos/TokiyoFallApp.swift), [compat.rs](crates/tokiyofall-providers/src/compat.rs)):
  - Upgraded native macOS voice capture (unaliased hardware-rate `Float32`, lookahead peak cap, passive fallback on mid-utterance recognition errors, non-interrupting TTS summary, 5-tap anti-aliasing WAV filter, `task_id` routing) and tightened `parse_whisper_json` noise/hallucination filtering.

### Verification Status
- `cargo test --workspace --offline`: **41 passed, 0 failed** (`tokiyofall-cli` 13, `tokiyofall-core` 5, `tokiyofall-mcp` 2, `tokiyofall-platform` 3, `tokiyofall-providers` 15, `tokiyofall-vision` 3), 0 warnings on macOS (`x86_64-apple-darwin`).
- `bash apps/macos/build_app.sh`: succeeded and signed `dist/TokiyoFall.app`.
- Live `tokiyofall desktop --no-browser --port 0` smoke test: verified `GET /`, `GET /api/health`, SSE `done` delivery on `POST /api/action`, `POST /api/transcribe`, and clean shutdown via `quit`.
- Platform note: `#[cfg(target_os = "windows")]` modules (`windows.rs`, `sample_windows_ram`, `MessageBoxW`) and `TokiyoFallWin.cs` were verified via cross-platform support unit tests and static review on macOS; native MSVC and `csc.exe` compilation run directly on Windows via `apps\windows\build_app.ps1`.

### Windows Gaming Laptop Setup (PowerShell)

1. Install **Rust** (`rustup`), ensure **Edge** or **Chrome** is available, and authenticate `agy` (`agy login`) or `opencode` (`opencode auth login`).
2. Copy your optional `.env` (for example `GROQ_API_KEY` for Whisper speech refinement) into the repo / bundle directory and build:
   ```powershell
   git clone https://github.com/aiboopathiraj/tokiyofall.git
   cd tokiyofall
   powershell -ExecutionPolicy Bypass -File apps\windows\build_app.ps1
   .\dist\TokiyoFall-Windows\TokiyoFall.exe
   ```
   Or launch the browser HUD directly without the C# tray wrapper:
   ```powershell
   cargo run --release -- desktop
   ```

## [0.1.0] - 2026-12-29

### Added
- Initial commit (`07ab7d1`): TokiyoFall native macOS Siri-style voice desktop agent (`tokiyofall-core`, `tokiyofall-platform`, `tokiyofall-vision`, `tokiyofall-overlay`, `tokiyofall-mcp`, `tokiyofall-providers`, `tokiyofall-cli`, and `apps/macos`).

mod assistant;
mod desktop;
mod tier0;

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::{Arg, ArgAction, Command as ClapCommand};
use tokio::sync::mpsc;
use tokiyofall_core::{SafetyPolicy, TokiyoConfig};
use tokiyofall_mcp::{run_stdio_mcp_server, ConfirmCallback, DesktopToolEngine};
use tokiyofall_overlay::{OverlayController, TerminalOverlay};
use tokiyofall_platform::{default_platform, PlatformBackend};
use tokiyofall_providers::{probe_agy, probe_opencode, AcpClient, AcpMcpServerSpec};
use tokiyofall_vision::prepare_observation;

use crate::assistant::{
    execute_goal, run_assistant_stdio, ProviderChoice, SocketConfirm, SocketOverlay, StdoutSink,
    WarmRuntime,
};

fn build_cli() -> ClapCommand {
    ClapCommand::new("tokiyofall")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Open-source Skydive-like desktop assistant powered by free `agy` and `opencode`")
        .subcommand_required(true)
        .arg(
            Arg::new("config")
                .long("config")
                .global(true)
                .value_name("PATH")
                .help("Optional path to config TOML"),
        )
        .subcommand(
            ClapCommand::new("doctor")
                .about("Check OS permissions, `agy` free quota, and `opencode` readiness"),
        )
        .subcommand(
            ClapCommand::new("observe")
                .about("Capture one redacted observation + Accessibility Tree + SoM payload")
                .arg(
                    Arg::new("no-image")
                        .long("no-image")
                        .action(ArgAction::SetTrue)
                        .help("Skip image capture/encoding (AX-only mode)"),
                )
                .arg(
                    Arg::new("save")
                        .long("save")
                        .value_name("PATH")
                        .help("Save annotated screenshot to file"),
                ),
        )
        .subcommand(
            ClapCommand::new("mcp-stdio")
                .about("Run the embedded stdio MCP server (`desktop_observe`, `desktop_run_steps`, ...)"),
        )
        .subcommand(
            ClapCommand::new("assistant-stdio")
                .about("Run structured JSON-lines assistant bridge for native Mac / GUI frontends"),
        )
        .subcommand(
            ClapCommand::new("desktop")
                .about("Launch cross-platform localhost Desktop UI + SSE bridge (Windows / macOS / Linux)")
                .arg(
                    Arg::new("port")
                        .long("port")
                        .default_value("0")
                        .help("Localhost TCP port (0 = ephemeral free port)"),
                )
                .arg(
                    Arg::new("no-browser")
                        .long("no-browser")
                        .action(ArgAction::SetTrue)
                        .help("Do not auto-open browser/app window (useful for external Tray/Edge host)"),
                ),
        )
        .subcommand(
            ClapCommand::new("acp-smoke")
                .about("Test ACP initialize + session/new handshake against `agy` or `opencode`")
                .arg(
                    Arg::new("provider")
                        .long("provider")
                        .default_value("agy")
                        .value_parser(["agy", "opencode"]),
                ),
        )
        .subcommand(
            ClapCommand::new("run")
                .about("Execute a natural-language desktop task using free providers with failover")
                .arg(Arg::new("goal").required(true))
                .arg(
                    Arg::new("provider")
                        .long("provider")
                        .default_value("auto")
                        .value_parser(["auto", "agy", "opencode"]),
                )
                .arg(
                    Arg::new("max-turns")
                        .long("max-turns")
                        .default_value("16"),
                )
                .arg(
                    Arg::new("auto-approve")
                        .long("auto-approve")
                        .action(ArgAction::SetTrue),
                ),
        )
        .subcommand(
            ClapCommand::new("daemon")
                .about("Run interactive warm command loop (`:doctor`, `:observe`, `:quit`, or desktop goal)"),
        )
}

pub struct MacDialogConfirm {
    pub auto_approve: bool,
}

#[async_trait]
impl ConfirmCallback for MacDialogConfirm {
    async fn confirm(&self, reason: &str) -> bool {
        if self.auto_approve {
            return true;
        }
        #[cfg(target_os = "macos")]
        {
            let escaped = reason.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!(
                "display dialog \"TokiyoFall Safety Gate:\\n{}\" buttons {{\"Deny\", \"Allow\"}} default button \"Deny\" with title \"TokiyoFall\"",
                escaped
            );
            if let Ok(out) = tokio::process::Command::new("osascript")
                .args(["-e", &script])
                .output()
                .await
            {
                let stdout = String::from_utf8_lossy(&out.stdout);
                return out.status.success() && stdout.contains("Allow");
            }
        }
        #[cfg(target_os = "windows")]
        {
            #[link(name = "user32")]
            extern "system" {
                fn MessageBoxW(
                    hwnd: isize,
                    text: *const u16,
                    caption: *const u16,
                    utype: u32,
                ) -> i32;
            }
            let text_owned = format!("TokiyoFall Safety Gate:\n{}", reason);
            let text_w: Vec<u16> = text_owned.encode_utf16().chain(std::iter::once(0)).collect();
            let cap_w: Vec<u16> = "TokiyoFall".encode_utf16().chain(std::iter::once(0)).collect();
            // MB_YESNO (0x4) | MB_ICONQUESTION (0x20) | MB_DEFBUTTON2 (0x100) | MB_TOPMOST (0x40000); IDYES = 6
            let res = tokio::task::spawn_blocking(move || unsafe {
                MessageBoxW(0, text_w.as_ptr(), cap_w.as_ptr(), 0x0004_0124)
            })
            .await
            .unwrap_or(0);
            return res == 6;
        }
        false
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let max_level = match std::env::var("TOKIYOFALL_LOG")
        .unwrap_or_else(|_| "info".into())
        .to_ascii_lowercase()
        .as_str()
    {
        "debug" => tracing::Level::DEBUG,
        "trace" => tracing::Level::TRACE,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    tracing_subscriber::fmt()
        .with_max_level(max_level)
        .with_writer(io::stderr)
        .init();

    // Finder/`open`-launched apps get a minimal PATH; add user tool dirs so
    // `opencode` and `agy` are found, then load API keys from optional `.env` files.
    tokiyofall_providers::augment_path_env();
    tokiyofall_providers::load_dotenv_candidates();

    let matches = build_cli().get_matches();
    let config_path = matches.get_one::<String>("config").map(PathBuf::from);
    let cfg = TokiyoConfig::load_or_default(config_path.as_deref())?;
    let platform = default_platform();

    match matches.subcommand() {
        Some(("doctor", _)) => cmd_doctor(&cfg, platform.as_ref()).await,
        Some(("observe", sub)) => {
            let no_image = sub.get_flag("no-image");
            let save = sub.get_one::<String>("save").map(PathBuf::from);
            cmd_observe(&cfg, platform.as_ref(), !no_image, save)
        }
        Some(("mcp-stdio", _)) => cmd_mcp_stdio(cfg, platform).await,
        Some(("assistant-stdio", _)) => run_assistant_stdio(cfg, platform).await,
        Some(("desktop", sub)) => {
            let port = sub
                .get_one::<String>("port")
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            let no_browser = sub.get_flag("no-browser");
            desktop::run_desktop_server(cfg, platform, port, no_browser).await
        }
        Some(("acp-smoke", sub)) => {
            let p = ProviderChoice::from_str(
                sub.get_one::<String>("provider").map(String::as_str).unwrap_or("agy"),
            );
            cmd_acp_smoke(&cfg, p).await
        }
        Some(("run", sub)) => {
            let goal = sub
                .get_one::<String>("goal")
                .cloned()
                .unwrap_or_default();
            let p = ProviderChoice::from_str(
                sub.get_one::<String>("provider").map(String::as_str).unwrap_or("auto"),
            );
            let max_turns = sub
                .get_one::<String>("max-turns")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(16);
            let auto_approve = sub.get_flag("auto-approve");
            let (prov, model, summary) = execute_goal(
                cfg,
                platform,
                goal,
                p,
                max_turns,
                auto_approve,
                None,
                Arc::new(AtomicBool::new(false)),
                Arc::new(StdoutSink),
                None,
                None,
            )
            .await?;
            println!("\n[{}:{}] {}", prov, model, summary);
            Ok(())
        }
        Some(("daemon", _)) => cmd_daemon(cfg, platform).await,
        _ => Ok(()),
    }
}

async fn cmd_doctor(cfg: &TokiyoConfig, platform: &dyn PlatformBackend) -> Result<()> {
    println!("=== TokiyoFall Doctor ===");

    let perms = platform.check_permissions();
    println!(
        "OS Permissions -> Screen Recording: {} | Accessibility: {}",
        if perms.screen_recording { "OK" } else { "MISSING" },
        if perms.accessibility { "OK" } else { "MISSING" }
    );
    for note in &perms.notes {
        println!("  * {}", note);
    }

    if let Ok(disp) = platform.display_info() {
        println!(
            "Display        -> {}x{} logical (scale {:.1}x)",
            disp.logical_width, disp.logical_height, disp.backing_scale
        );
    }

    let ram = tokiyofall_core::RamSnapshot::sample();
    println!(
        "Memory         -> {} MB free / {} MB total (Reserve {} MB | Max Parallel Tasks: {} | Max ACP Workers: {})",
        ram.available_mb, ram.total_mb, ram.reserve_mb, ram.max_concurrent_tasks, ram.max_acp_workers
    );

    let agy = probe_agy(&cfg.providers.agy.binary).await;
    println!(
        "Provider: agy  -> installed: {} | version: {}",
        agy.installed,
        agy.version.as_deref().unwrap_or("-")
    );
    if let Some(q) = &agy.quota {
        let w = q
            .weekly_remaining
            .map(|v| format!("{:.0}%", v * 100.0))
            .unwrap_or_else(|| "-".into());
        let h5 = q
            .five_hour_remaining
            .map(|v| format!("{:.0}%", v * 100.0))
            .unwrap_or_else(|| "-".into());
        println!("  quota        : Weekly {} remaining | 5h {} remaining", w, h5);
        if q.min_remaining.unwrap_or(1.0) < 0.15 {
            println!("  router hint  : agy quota <15%; Hybrid prioritizes OpenCode if authenticated");
        }
    } else if let Some(usage) = &agy.usage_json {
        println!("  usage --json : {}", usage);
    }
    if let Some(note) = &agy.note {
        println!("  note         : {}", note);
    }

    let oc = probe_opencode(&cfg.providers.opencode.binary, &cfg.providers.opencode.serve_url).await;
    println!(
        "Provider: opencode -> installed: {} | version: {} | auth: {} | serve({}): {}",
        oc.installed,
        oc.version.as_deref().unwrap_or("-"),
        if oc.authenticated { "OK" } else { "MISSING" },
        cfg.providers.opencode.serve_url,
        if oc.serve_reachable { "reachable" } else { "not running" }
    );
    if !oc.available_models.is_empty() {
        let preview: Vec<&str> = oc.available_models.iter().take(5).map(String::as_str).collect();
        let more = oc.available_models.len().saturating_sub(preview.len());
        if more > 0 {
            println!("  models       : {} (+{} more)", preview.join(", "), more);
        } else {
            println!("  models       : {}", preview.join(", "));
        }
    }
    if let Some(warn) = &oc.proxy_warning {
        println!("  warning      : {}", warn);
    }
    if let Some(note) = &oc.note {
        println!("  note         : {}", note);
    }

    println!(
        "Routing Mode   -> {:?} | Vision Pool: {:?} | Text Pool: {:?}",
        cfg.providers.routing_mode,
        cfg.providers.opencode.vision_pool,
        cfg.providers.opencode.text_pool
    );

    let compat = tokiyofall_providers::discover_compat_endpoints(
        &cfg.providers.local_fallback_url,
        &cfg.providers.local_fallback_model,
    )
    .await;
    if compat.is_empty() {
        println!(
            "Compat Fallback -> none detected (optional: Ollama on :11434, or GEMINI_API_KEY / GROQ_API_KEY / OPENROUTER_API_KEY / OPENCODE_API_KEY)"
        );
    } else {
        let names: Vec<String> = compat
            .iter()
            .map(|e| format!("{} ({})", e.name, e.model))
            .collect();
        println!("Compat Fallback -> {}", names.join(", "));
    }
    Ok(())
}

fn cmd_observe(
    cfg: &TokiyoConfig,
    platform: &dyn PlatformBackend,
    include_image: bool,
    save: Option<PathBuf>,
) -> Result<()> {
    let t0 = Instant::now();
    let frame = platform.capture_screen()?;
    let elements = platform.extract_ax_tree(60)?;
    let policy = SafetyPolicy::new(cfg.safety.clone());
    let obs = prepare_observation(
        &frame,
        &elements,
        &cfg.vision,
        &policy,
        include_image,
        cfg.vision.som_enabled,
        None,
    )?;
    let elapsed_ms = t0.elapsed().as_millis();

    println!(
        "Captured in {} ms | App: {} ({}) | Logical: {}x{} | Elements: {} | Redacted: {} | Payload: {} KB ({})",
        elapsed_ms,
        obs.window.app_name,
        obs.window.bundle_id,
        obs.display.logical_width,
        obs.display.logical_height,
        elements.len(),
        obs.redacted_regions,
        obs.image_bytes_len / 1024,
        obs.mime_type.as_deref().unwrap_or("none")
    );
    println!("\nAX Legend:\n{}", obs.ax_legend);

    if let (Some(path), Some(b64)) = (save, &obs.image_base64) {
        let bytes = STANDARD.decode(b64)?;
        std::fs::write(&path, bytes)?;
        println!("\nSaved annotated observation to {}", path.display());
    }
    Ok(())
}

async fn cmd_mcp_stdio(cfg: TokiyoConfig, platform: Arc<dyn PlatformBackend>) -> Result<()> {
    let aborted = Arc::new(AtomicBool::new(false));
    let guard = platform.start_input_guard(
        cfg.safety.human_takeover_px,
        cfg.safety.double_esc_window_ms,
    )?;
    let mut rx = guard.subscribe();
    let aborted_watch = aborted.clone();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            tracing::warn!(event = ?ev, "Physical takeover or emergency stop detected");
            aborted_watch.store(true, Ordering::Relaxed);
        }
    });

    let auto_approve = std::env::var("TOKIYOFALL_AUTO_APPROVE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let ui_sock = std::env::var("TOKIYOFALL_UI_SOCK")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let overlay: Arc<dyn OverlayController> = match &ui_sock {
        Some(p) => SocketOverlay::new(p.clone()),
        None => TerminalOverlay::new(),
    };
    let confirm: Arc<dyn ConfirmCallback> = match &ui_sock {
        Some(p) => Arc::new(SocketConfirm::new(p.clone(), auto_approve)),
        None => Arc::new(MacDialogConfirm { auto_approve }),
    };

    let engine = Arc::new(DesktopToolEngine::new(
        platform,
        cfg,
        overlay,
        confirm,
        None,
        aborted,
    ));
    run_stdio_mcp_server(engine).await
}

async fn cmd_acp_smoke(cfg: &TokiyoConfig, choice: ProviderChoice) -> Result<()> {
    let (program, args): (&str, Vec<&str>) = match choice {
        ProviderChoice::OpenCode => (&cfg.providers.opencode.binary, vec!["--print-logs", "acp"]),
        _ => (&cfg.providers.agy.binary, vec!["acp"]),
    };

    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            tracing::info!("ACP event: {:?}", ev);
        }
    });

    let self_exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
    let t0 = Instant::now();
    let mut client = AcpClient::spawn_process(program, &args, &cwd, tx).await?;
    let caps = client.initialize().await?;
    let sid = client
        .new_session(
            &cwd,
            vec![AcpMcpServerSpec {
                name: "tokiyofall".into(),
                command: self_exe,
                args: vec!["mcp-stdio".into()],
                env: vec![],
            }],
        )
        .await?;
    println!(
        "ACP handshake succeeded in {} ms | provider={} | session_id={} | supports_image={}",
        t0.elapsed().as_millis(),
        program,
        sid,
        caps.supports_image_prompt
    );
    client.shutdown().await;
    Ok(())
}

async fn cmd_daemon(cfg: TokiyoConfig, platform: Arc<dyn PlatformBackend>) -> Result<()> {
    println!("=== TokiyoFall Warm Daemon ===");
    cmd_doctor(&cfg, platform.as_ref()).await?;
    println!("\nType a desktop goal (or :doctor, :observe, :quit):");
    let warm_rt = WarmRuntime::new();

    let mut line = String::new();
    loop {
        print!("\ntokiyofall> ");
        io::stdout().flush()?;
        line.clear();
        if io::stdin().read_line(&mut line)? == 0 {
            break;
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        match input {
            ":quit" | ":exit" | "exit" | "quit" => break,
            ":doctor" => cmd_doctor(&cfg, platform.as_ref()).await?,
            ":observe" => cmd_observe(&cfg, platform.as_ref(), true, None)?,
            goal => {
                match execute_goal(
                    cfg.clone(),
                    platform.clone(),
                    goal.to_string(),
                    ProviderChoice::Auto,
                    16,
                    false,
                    None,
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(StdoutSink),
                    Some(warm_rt.clone()),
                    Some("cli-daemon".to_string()),
                )
                .await
                {
                    Ok((prov, model, summary)) => {
                        println!("\n[{}:{}] {}", prov, model, summary);
                    }
                    Err(e) => eprintln!("Error: {}", e),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_all_subcommands() {
        let m1 = build_cli().try_get_matches_from(["tokiyofall", "doctor"]).unwrap();
        assert_eq!(m1.subcommand_name(), Some("doctor"));

        let m2 = build_cli()
            .try_get_matches_from(["tokiyofall", "run", "Open Safari", "--provider", "agy"])
            .unwrap();
        assert_eq!(m2.subcommand_name(), Some("run"));

        let m3 = build_cli().try_get_matches_from(["tokiyofall", "assistant-stdio"]).unwrap();
        assert_eq!(m3.subcommand_name(), Some("assistant-stdio"));

        let m4 = build_cli()
            .try_get_matches_from(["tokiyofall", "desktop", "--port", "43120", "--no-browser"])
            .unwrap();
        assert_eq!(m4.subcommand_name(), Some("desktop"));
        let d_sub = m4.subcommand_matches("desktop").unwrap();
        assert_eq!(d_sub.get_one::<String>("port").map(String::as_str), Some("43120"));
        assert!(d_sub.get_flag("no-browser"));
    }
}

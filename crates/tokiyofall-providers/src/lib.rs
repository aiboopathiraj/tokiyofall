pub mod acp;
pub mod agy;
pub mod compat;
pub mod opencode;
pub mod router;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Resolves a `.cmd` / `.bat` shim path across candidate `PATH` directories (used on Windows
/// for npm-installed CLIs like `opencode.cmd` / `agy.cmd` where `CreateProcessW` skips PATHEXT).
pub fn resolve_cmd_shim_in_dirs(program: &str, dirs: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let p = std::path::Path::new(trimmed);
    if p.is_absolute() || trimmed.contains('\\') || trimmed.contains('/') {
        if lower.ends_with(".cmd") || lower.ends_with(".bat") {
            return Some(p.to_path_buf());
        }
        for ext in [".cmd", ".bat"] {
            let cand = std::path::PathBuf::from(format!("{}{}", trimmed, ext));
            if cand.is_file() {
                return Some(cand);
            }
        }
        return None;
    }
    if lower.ends_with(".exe") {
        return None;
    }
    for dir in dirs {
        if dir.join(format!("{}.exe", trimmed)).is_file() {
            return None;
        }
        for ext in [".cmd", ".bat"] {
            let cand = dir.join(format!("{}{}", trimmed, ext));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Builds a `tokio::process::Command` that handles Windows `.cmd`/`.bat` shims (`agy.cmd`,
/// `opencode.cmd`) cleanly without spawning visible console windows.
pub fn provider_command(program: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        if let Some(shim) = resolve_cmd_shim_in_dirs(program, &dirs) {
            let mut cmd = tokio::process::Command::new("cmd");
            cmd.arg("/C").arg(shim);
            cmd.creation_flags(CREATE_NO_WINDOW);
            return cmd;
        }
        let mut cmd = tokio::process::Command::new(program);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    {
        tokio::process::Command::new(program)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_npm_cmd_shims_when_exe_missing() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("opencode.cmd");
        std::fs::write(&shim, "@echo off").unwrap();
        assert_eq!(
            resolve_cmd_shim_in_dirs("opencode", &[dir.path().to_path_buf()]),
            Some(shim)
        );
        std::fs::write(dir.path().join("opencode.exe"), "").unwrap();
        assert_eq!(
            resolve_cmd_shim_in_dirs("opencode", &[dir.path().to_path_buf()]),
            None
        );
    }
}

pub use acp::{
    is_auth_or_unavailable_error, is_model_unavailable_error, is_quota_or_rate_limit_error,
    AcpCapabilities, AcpClient, AcpEvent, AcpMcpServerSpec, AcpPromptBlock, AcpSessionInfo,
};
pub use agy::{parse_agy_quota, probe_agy, run_agy_print_json, AgyProbe, AgyQuotaSummary};
pub use compat::{
    augment_path_env, call_compat_chat, discover_compat_endpoints, load_dotenv_candidates,
    parse_whisper_json, transcribe_wav_file, CompatEndpoint, CompatVendor,
};
pub use opencode::{parse_opencode_models, probe_opencode, OpenCodeProbe, OpenCodeServeClient};
pub use router::{ModelSlot, ProviderRouter, RouterSelection, TaskTier, OPENCODE_DEFAULT_MODEL};

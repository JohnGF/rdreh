//! Execution of hub wrappers advertised by [`crate::catalog::hub`].
//!
//! Spawns `fish -lc "<function> <quoted argv>"`, stripping blocked tokens from
//! the child environment. Missing wrapper or non-zero exit is reported faithfully.

use std::time::Duration;

use crate::catalog::hub::{
    HUB_TIMEOUT_SECONDS, HubArgError, HubWrapper, child_env, hub_wrapper_for_tool,
    fish_command, parse_args,
};

const COMMAND_NOT_FOUND: i32 = 127;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubRun {
    pub wrapper: String,
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub ok: bool,
}

impl HubRun {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "wrapper": self.wrapper,
            "command": self.command,
            "exit_code": self.exit_code,
            "stdout": self.stdout,
            "stderr": self.stderr,
            "ok": self.ok,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubError {
    UnknownTool(String),
    RejectedArgument(HubArgError),
    FishMissing,
    WrapperMissing { name: String, stderr: String },
    Timeout,
    SpawnFailed(String),
}

impl HubError {
    pub const fn code(&self) -> &'static str {
        match self {
            HubError::UnknownTool(_) => "unknown_tool",
            HubError::RejectedArgument(_) => "invalid_argument",
            HubError::FishMissing => "unavailable",
            HubError::WrapperMissing { .. } => "unavailable",
            HubError::Timeout => "timeout",
            HubError::SpawnFailed(_) => "spawn_failed",
        }
    }

    pub fn message(&self) -> String {
        match self {
            HubError::UnknownTool(tool) => format!("no hub wrapper advertises '{tool}'"),
            HubError::RejectedArgument(error) => error.to_string(),
            HubError::FishMissing => {
                "hub wrappers are fish functions and cannot run without fish on PATH".to_string()
            }
            HubError::WrapperMissing { name, stderr } => format!(
                "hub wrapper '{name}' is not available in the login shell: {}",
                stderr.trim()
            ),
            HubError::Timeout => {
                format!("wrapper timed out after {HUB_TIMEOUT_SECONDS}s")
            }
            HubError::SpawnFailed(error) => format!("failed to spawn fish: {error}"),
        }
    }
}

impl std::fmt::Display for HubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for HubError {}

/// Run the wrapper behind an advertised tool name.
pub async fn run_tool(tool: &str, arg: &str) -> Result<HubRun, HubError> {
    let wrapper =
        hub_wrapper_for_tool(tool).ok_or_else(|| HubError::UnknownTool(tool.into()))?;
    run_wrapper(wrapper, arg).await
}

/// Run one hub wrapper with caller arguments.
pub async fn run_wrapper(wrapper: &HubWrapper, arg: &str) -> Result<HubRun, HubError> {
    let argv = parse_args(wrapper, arg).map_err(HubError::RejectedArgument)?;
    let command = fish_command(wrapper, &argv);

    let base: Vec<(String, String)> = std::env::vars().collect();
    let mut cmd = tokio::process::Command::new("fish");
    cmd.arg("-lc")
        .arg(&command)
        .env_clear()
        .envs(child_env(&base))
        .kill_on_drop(true);

    let output = tokio::time::timeout(Duration::from_secs(HUB_TIMEOUT_SECONDS), cmd.output())
        .await
        .map_err(|_| HubError::Timeout)?
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                HubError::FishMissing
            } else {
                HubError::SpawnFailed(error.to_string())
            }
        })?;

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = tail_chars(&String::from_utf8_lossy(&output.stdout), 20_000);
    let stderr = tail_chars(&String::from_utf8_lossy(&output.stderr), 8_000);

    if exit_code == COMMAND_NOT_FOUND {
        return Err(HubError::WrapperMissing {
            name: wrapper.name.to_string(),
            stderr,
        });
    }

    Ok(HubRun {
        wrapper: wrapper.name.to_string(),
        command,
        exit_code,
        stdout,
        stderr,
        ok: output.status.success(),
    })
}

fn tail_chars(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

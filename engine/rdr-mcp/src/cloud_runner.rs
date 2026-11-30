//! Execution of the cloud wrappers advertised by [`crate::catalog::cloud`].
//!
//! Each call spawns `fish -lc "<function> <quoted argv>"`, exactly as
//! `laya/mcp/cloud.py` does, with provider credentials stripped from the child
//! environment. Failure is never laundered into success: a missing fish or a
//! missing wrapper function comes back as [`CloudError::Unavailable`], and a
//! non-zero exit code is reported with `ok = false`.

use std::time::Duration;

use crate::catalog::cloud::{
    CLOUD_TIMEOUT_SECONDS, CloudArgError, CloudWrapper, child_env, cloud_wrapper_for_tool,
    fish_command, parse_args,
};

/// Non-zero exit code a POSIX shell uses for "command not found".
const COMMAND_NOT_FOUND: i32 = 127;

/// One wrapper run, field-for-field with the Python dict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudRun {
    pub wrapper: String,
    pub command: String,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub ok: bool,
}

impl CloudRun {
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

/// Why a wrapper could not be run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloudError {
    /// The tool name does not resolve to a wrapper.
    UnknownTool(String),
    /// The caller's argument string was refused.
    RejectedArgument(CloudArgError),
    /// `fish` is not installed.
    FishMissing,
    /// The wrapper function is not defined in the login shell.
    WrapperMissing { name: String, stderr: String },
    /// The child did not finish inside [`CLOUD_TIMEOUT_SECONDS`].
    Timeout,
    /// The child could not be spawned at all.
    SpawnFailed(String),
}

impl CloudError {
    /// A stable code for the MCP error envelope.
    pub const fn code(&self) -> &'static str {
        match self {
            CloudError::UnknownTool(_) => "unknown_tool",
            CloudError::RejectedArgument(_) => "invalid_argument",
            CloudError::FishMissing => "unavailable",
            CloudError::WrapperMissing { .. } => "unavailable",
            CloudError::Timeout => "timeout",
            CloudError::SpawnFailed(_) => "spawn_failed",
        }
    }

    pub fn message(&self) -> String {
        match self {
            CloudError::UnknownTool(tool) => format!("no cloud wrapper advertises '{tool}'"),
            CloudError::RejectedArgument(error) => error.to_string(),
            CloudError::FishMissing => {
                "cloud wrappers are fish functions and cannot run without fish on PATH".to_string()
            }
            CloudError::WrapperMissing { name, stderr } => format!(
                "cloud wrapper '{name}' is not available in the login shell: {}",
                stderr.trim()
            ),
            CloudError::Timeout => {
                format!("wrapper timed out after {CLOUD_TIMEOUT_SECONDS}s")
            }
            CloudError::SpawnFailed(error) => format!("failed to spawn fish: {error}"),
        }
    }
}

impl std::fmt::Display for CloudError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for CloudError {}

/// Run the wrapper behind an advertised tool name.
pub async fn run_tool(tool: &str, arg: &str) -> Result<CloudRun, CloudError> {
    let wrapper =
        cloud_wrapper_for_tool(tool).ok_or_else(|| CloudError::UnknownTool(tool.into()))?;
    run_wrapper(wrapper, arg).await
}

/// Run one wrapper with a caller-supplied argument string.
pub async fn run_wrapper(wrapper: &CloudWrapper, arg: &str) -> Result<CloudRun, CloudError> {
    let argv = parse_args(wrapper, arg).map_err(CloudError::RejectedArgument)?;
    let command = fish_command(wrapper, &argv);

    let base: Vec<(String, String)> = std::env::vars().collect();
    let mut cmd = tokio::process::Command::new("fish");
    cmd.arg("-lc")
        .arg(&command)
        .env_clear()
        .envs(child_env(&base))
        .kill_on_drop(true);

    let output = tokio::time::timeout(Duration::from_secs(CLOUD_TIMEOUT_SECONDS), cmd.output())
        .await
        .map_err(|_| CloudError::Timeout)?
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CloudError::FishMissing
            } else {
                CloudError::SpawnFailed(error.to_string())
            }
        })?;

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = tail_chars(&String::from_utf8_lossy(&output.stdout), 20_000);
    let stderr = tail_chars(&String::from_utf8_lossy(&output.stderr), 8_000);

    if exit_code == COMMAND_NOT_FOUND {
        return Err(CloudError::WrapperMissing {
            name: wrapper.name.to_string(),
            stderr,
        });
    }

    Ok(CloudRun {
        wrapper: wrapper.name.to_string(),
        command,
        exit_code,
        stdout,
        stderr,
        ok: output.status.success(),
    })
}

/// Python's `text[-n:]` on a UTF-8 string: the last `n` characters.
fn tail_chars(text: &str, n: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(n)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unknown_tool_is_unavailable_not_a_placeholder() {
        let error = cloud_wrapper_for_tool("cloud_bogus");
        assert!(error.is_none());
        assert_eq!(
            CloudError::UnknownTool("cloud_bogus".into()).code(),
            "unknown_tool"
        );
    }

    #[test]
    fn metacharacters_are_rejected_before_spawning() {
        let wrapper = crate::catalog::cloud::cloud_wrapper("aws").expect("aws");
        let error = parse_args(wrapper, "s3 ls; rm -rf /").expect_err("refused");
        assert_eq!(
            CloudError::RejectedArgument(error).code(),
            "invalid_argument"
        );
    }

    #[test]
    fn tail_chars_counts_characters_not_bytes() {
        assert_eq!(tail_chars("áéíóú", 2), "óú");
        assert_eq!(tail_chars("ab", 10), "ab");
        assert_eq!(tail_chars("ab", 0), "");
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(CloudError::FishMissing.code(), "unavailable");
        assert_eq!(CloudError::Timeout.code(), "timeout");
        assert!(CloudError::FishMissing.message().contains("fish"));
    }
}

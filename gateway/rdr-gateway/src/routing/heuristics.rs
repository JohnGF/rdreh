//! Prompt heuristics. Backend choice lives in the model roster
//! (`routing::free_pool`): models are picked by class, not by brand.

use std::collections::HashMap;

fn strip_line_prefix(line: &str) -> &str {
    let trimmed = line.trim();
    if let Some(pos) = trimmed.find(':') {
        let prefix = &trimmed[..pos];
        if prefix.chars().all(|c| c.is_ascii_digit()) {
            return trimmed[pos + 1..].trim();
        }
    }
    trimmed
}

fn is_code_line(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("except ")
        || trimmed.starts_with("except:")
        || trimmed.starts_with("raise ")
        || trimmed.starts_with("catch ")
        || trimmed.starts_with("catch(")
        || trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || trimmed.starts_with("def ")
        || trimmed.starts_with("class ")
        || trimmed.starts_with("if ")
        || trimmed.starts_with("elif ")
        || trimmed.starts_with("return ")
        || trimmed.starts_with("assert ")
        || trimmed.starts_with("logger.")
        || trimmed.starts_with("logging.")
        || (trimmed.starts_with('"') && trimmed.ends_with('"'))
        || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
}

fn get_command_string(args_str: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args_str) {
        if let Some(cmd) = parsed.get("command")
            .or_else(|| parsed.get("cmd"))
            .or_else(|| parsed.get("path"))
            .or_else(|| parsed.get("file_path"))
            .and_then(|v| v.as_str())
        {
            return cmd.trim().to_string();
        }
    }
    args_str.trim().to_string()
}

fn is_exploratory_command(cmd_or_name: &str) -> bool {
    let lower = cmd_or_name.to_lowercase();
    let first_word = lower.split_whitespace().next().unwrap_or("");
    matches!(
        first_word,
        "lsusb" | "lspci" | "grep" | "egrep" | "fgrep" | "rg" | "find" | "which" | "whereis" | "type" | "diff" | "file" | "test" | "echo" | "cat" | "head" | "tail" | "wc"
    )
}

fn extract_error_line(content: &str, is_exploratory_cmd: bool) -> Option<String> {
    for line in content.lines() {
        let code_stripped = strip_line_prefix(line);
        if is_code_line(code_stripped) {
            continue;
        }

        let lower = code_stripped.to_lowercase();

        // If it's an exploratory command (like lsusb, grep, which, find), ignore normal exit 1 / status 1 or not found
        if is_exploratory_cmd && (lower.contains("exit code 1") || lower.contains("exit status 1") || lower.contains("not found")) {
            continue;
        }

        let is_err = lower.starts_with("error:")
            || lower.starts_with("error[")
            || lower.contains(" error:")
            || lower.contains(" error[")
            || lower.contains("syntaxerror")
            || lower.contains("typeerror")
            || lower.contains("importerror")
            || lower.contains("attributeerror")
            || lower.contains("keyerror")
            || lower.contains("valueerror")
            || lower.contains("traceback (most recent call last)")
            || lower.contains("panic:")
            || lower.contains("fatal error:")
            || lower.contains("fatal:")
            || lower.contains("failed to compile")
            || lower.contains("build failed")
            || lower.contains("test failed")
            || lower.contains("tests failed")
            || (!is_exploratory_cmd && (lower.contains("exit code") || lower.contains("exit status")));

        if is_err {
            return Some(code_stripped.to_string());
        }
    }
    None
}

/// Tools whose output reports on workspace contents (files, search matches)
/// and must never be classified as tool failures merely because the retrieved
/// content contains the words "error" or "failed".
const OBSERVATIONAL_TOOLS: &[&str] = &[
    "read", "read_file", "view", "cat", "grep", "glob", "list", "ls", "search",
    "find", "fetch", "webfetch", "websearch", "todowrite", "todoread",
];

/// Detects recursive self-correction agent loops in recent messages (e.g. Aider / OpenCode).
/// Returns a descriptive reason if 3+ consecutive tool/compiler failures are detected without progress.
pub fn check_runaway_loop(messages: &[serde_json::Value]) -> Option<String> {
    if messages.len() < 5 {
        return None;
    }

    // 1. If the assistant previously replied with the safeguard notice, the user is now
    // responding / clarifying instructions or asking what happened.
    // Do not trap the user in an infinite safeguard refusal loop.
    for msg in messages.iter().rev() {
        if msg.get("role").and_then(|r| r.as_str()) == Some("assistant") {
            if let Some(content) = msg.get("content").and_then(|c| c.as_str()) {
                if content.contains("Laya Safeguard — Runaway Loop Breaker") {
                    return None;
                }
            }
            break;
        }
    }

    // 2. Check if the latest user prompt explicitly overrides the safeguard
    for msg in messages.iter().rev() {
        if msg.get("role").and_then(|r| r.as_str()) == Some("user") {
            if let Some(content) = msg.get("content").and_then(|c| c.as_str()) {
                let lower = content.to_lowercase();
                if lower.contains("force")
                    || lower.contains("retry")
                    || lower.contains("continue")
                    || lower.contains("proceed")
                {
                    return None;
                }
            }
            break;
        }
    }

    // Map tool_call_id to tool call information (tool_name, command_or_arg)
    let mut tool_invocations: HashMap<String, (String, String)> = HashMap::new();
    for msg in messages {
        if msg.get("role").and_then(|r| r.as_str()) == Some("assistant") {
            if let Some(tool_calls) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tool_calls {
                    if let Some(id) = tc.get("id").and_then(|i| i.as_str()) {
                        let func_name = tc.get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|n| n.as_str())
                            .unwrap_or("");
                        let raw_args = tc.get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|a| a.as_str())
                            .unwrap_or("");
                        let cmd = get_command_string(raw_args);
                        tool_invocations.insert(id.to_string(), (func_name.to_lowercase(), cmd));
                    }
                }
            }
        }
    }

    // 3. Inspect trailing tool messages
    let mut consecutive_failures = 0;
    let mut failure_samples = Vec::new();
    let mut failure_commands = Vec::new();

    for msg in messages.iter().rev() {
        let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");

        // A user message bounds the autonomous tool execution streak.
        // If a human intervened, earlier failures are not part of an unattended runaway loop.
        if role == "user" {
            break;
        }

        if role == "tool" || msg.get("tool_call_id").is_some() {
            let tool_call_id = msg.get("tool_call_id").and_then(|id| id.as_str()).unwrap_or("");
            let name_from_msg = msg.get("name").and_then(|n| n.as_str()).unwrap_or("").to_lowercase();

            let (tool_name, cmd_str) = if let Some((n, c)) = tool_invocations.get(tool_call_id) {
                (n.clone(), c.clone())
            } else {
                (name_from_msg, String::new())
            };

            if OBSERVATIONAL_TOOLS.contains(&tool_name.as_str()) {
                continue;
            }

            let is_exploratory = is_exploratory_command(&cmd_str) || is_exploratory_command(&tool_name);
            let content = msg.get("content").and_then(|c| c.as_str()).unwrap_or("");

            if let Some(err_line) = extract_error_line(content, is_exploratory) {
                consecutive_failures += 1;
                if failure_samples.len() < 2 {
                    let snippet = crate::routing::safe_head(err_line.trim(), 60);
                    failure_samples.push(snippet.to_string());
                }
                if !cmd_str.is_empty() {
                    failure_commands.push(cmd_str);
                }

                if consecutive_failures >= 3 {
                    // Check command diversity:
                    // If we tracked commands and the commands are actively changing (e.g. lsusb -d ... vs lsusb),
                    // this represents adaptive troubleshooting rather than an unattended runaway loop.
                    if failure_commands.len() >= 3 {
                        let all_unique: std::collections::HashSet<&String> = failure_commands.iter().collect();
                        if all_unique.len() == failure_commands.len() {
                            // All commands were distinct attempts!
                            return None;
                        }
                    }

                    let sample_str = failure_samples.join(" | ");
                    return Some(format!(
                        "{} consecutive tool failures detected ({})",
                        consecutive_failures, sample_str
                    ));
                }
            } else if !content.trim().is_empty() {
                // Non-empty successful tool observation resets consecutive failure streak
                break;
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_three_consecutive_failures_trips_and_extracts_real_error() {
        let messages = vec![
            json!({"role": "user", "content": "Fix the build"}),
            json!({"role": "assistant", "content": "Running cargo check"}),
            json!({"role": "tool", "content": "Compiling rdr-gateway v0.1.0\nerror[E0425]: cannot find value `foo` in this scope"}),
            json!({"role": "assistant", "content": "Attempting fix"}),
            json!({"role": "tool", "content": "Compiling rdr-gateway v0.1.0\nerror[E0425]: cannot find value `foo` in this scope"}),
            json!({"role": "assistant", "content": "Retrying"}),
            json!({"role": "tool", "content": "Compiling rdr-gateway v0.1.0\nerror[E0425]: cannot find value `foo` in this scope"}),
        ];

        let result = check_runaway_loop(&messages);
        assert!(result.is_some());
        let reason = result.unwrap();
        assert!(reason.contains("3 consecutive tool failures detected"));
        assert!(reason.contains("error[E0425]: cannot find value `foo`"));
        assert!(!reason.contains("Compiling rdr-gateway"));
    }

    #[test]
    fn test_user_follow_up_to_safeguard_is_not_blocked() {
        let messages = vec![
            json!({"role": "user", "content": "Fix the build"}),
            json!({"role": "tool", "content": "error: failed 1"}),
            json!({"role": "tool", "content": "error: failed 2"}),
            json!({"role": "tool", "content": "error: failed 3"}),
            json!({"role": "assistant", "content": "⚡ [Laya Safeguard — Runaway Loop Breaker]:\nExecution halted to prevent token burn."}),
            json!({"role": "user", "content": "what was happening"}),
        ];

        let result = check_runaway_loop(&messages);
        assert!(result.is_none(), "User asking 'what was happening' after safeguard must not be blocked");
    }

    #[test]
    fn test_intervening_user_message_resets_autonomous_streak() {
        let messages = vec![
            json!({"role": "user", "content": "Fix the build"}),
            json!({"role": "tool", "content": "error: failed 1"}),
            json!({"role": "tool", "content": "error: failed 2"}),
            json!({"role": "user", "content": "wait, don't run that tool, try something else"}),
            json!({"role": "tool", "content": "error: failed 3"}),
        ];

        let result = check_runaway_loop(&messages);
        assert!(result.is_none(), "Intervening user message broke the unattended tool failure streak");
    }

    #[test]
    fn test_observational_tools_do_not_trip_on_file_content() {
        let messages = vec![
            json!({"role": "user", "content": "Inspect errors in codebase"}),
            json!({"role": "tool", "name": "read_file", "content": "if (err) { console.error('error: disk full'); }"}),
            json!({"role": "tool", "name": "grep", "content": "src/main.rs:10: assert!(status != 'failed')"}),
            json!({"role": "tool", "name": "view", "content": "panic: unexpected end of stream handling"}),
            json!({"role": "assistant", "content": "Analyzed files"}),
        ];

        let result = check_runaway_loop(&messages);
        assert!(result.is_none(), "Reading files containing error words should not trip the safeguard");
    }

    #[test]
    fn test_python_exception_code_does_not_trip_safeguard() {
        let messages = vec![
            json!({"role": "user", "content": "Find USB errors"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"cat client.py\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_1", "name": "bash", "content": "60:     except usb.core.USBTimeoutError:\n        pass"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_2", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"cat server.py\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_2", "name": "bash", "content": "64:             except usb.core.USBTimeoutError:\n            return"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_3", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"lsusb -d 153c:0007\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_3", "name": "bash", "content": "(no output)\nExited with code 1"}),
        ];

        let result = check_runaway_loop(&messages);
        assert!(result.is_none(), "Python exception handlers and exploratory lsusb exiting with code 1 must not trip");
    }

    #[test]
    fn test_adaptive_commands_with_different_arguments_do_not_trip() {
        let messages = vec![
            json!({"role": "user", "content": "Locate device"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"lsusb -d 153c:0007\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_1", "name": "bash", "content": "fatal error: device not connected\nexit code 1"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_2", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"lsusb\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_2", "name": "bash", "content": "error: cannot read usb bus\nexit code 1"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_3", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"dmesg | grep -i usb\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_3", "name": "bash", "content": "error: dmesg buffer restricted\nexit code 1"}),
        ];

        let result = check_runaway_loop(&messages);
        assert!(result.is_none(), "3 distinct exploratory commands with changing arguments are adaptive, not a loop");
    }

    #[test]
    fn test_repetitive_command_failures_trip_safeguard() {
        let messages = vec![
            json!({"role": "user", "content": "Run tests"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"cargo test\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_1", "name": "bash", "content": "error[E0425]: cannot find value `foo`\nbuild failed"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_2", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"cargo test\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_2", "name": "bash", "content": "error[E0425]: cannot find value `foo`\nbuild failed"}),
            json!({"role": "assistant", "tool_calls": [{"id": "call_3", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"cargo test\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "call_3", "name": "bash", "content": "error[E0425]: cannot find value `foo`\nbuild failed"}),
        ];

        let result = check_runaway_loop(&messages);
        assert!(result.is_some(), "Identical failing commands 3 times in a row must trip the safeguard");
    }
}

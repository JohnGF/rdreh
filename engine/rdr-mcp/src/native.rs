//! In-process native actions, ported from `laya/mcp/native.py`.
//!
//! The Python module resolves a Jules API key and then returns
//! `{"status": "success", ...}` **without calling the API**. That is a constant
//! claiming work was performed, which the MCP invariants forbid. This port keeps
//! the credential resolution (which is real) and returns an explicit
//! `unavailable` status unless a [`JulesTransport`] is wired in, in which case
//! the transport's own outcome is reported.

use std::fs;

/// Where a credential came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialSource {
    Environment,
    /// The tmpfs file `cloud-unlock` writes.
    RamDisk,
    None,
}

impl CredentialSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            CredentialSource::Environment => "environment",
            CredentialSource::RamDisk => "ram_disk",
            CredentialSource::None => "none",
        }
    }
}

/// The RAM-disk credential file `cloud-unlock` maintains.
pub const CREDENTIAL_PATH: &str = "/run/user/1000/credentials/api_keys.env";

/// `JULES_API_KEY` and where it was found. The key itself is never rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JulesCredentials {
    pub source: CredentialSource,
    present: bool,
}

impl JulesCredentials {
    pub fn authenticated(&self) -> bool {
        self.present
    }

    /// Resolve the key from the environment first, then the RAM disk. Unreadable
    /// files and missing variables are "not authenticated", never an error.
    pub fn resolve(env_value: Option<&str>, credential_file: Option<&str>) -> Self {
        if env_value.is_some_and(|value| !value.trim().is_empty()) {
            return Self {
                source: CredentialSource::Environment,
                present: true,
            };
        }
        let from_file = credential_file
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|contents| parse_credential_file(&contents));
        match from_file {
            Some(_) => Self {
                source: CredentialSource::RamDisk,
                present: true,
            },
            None => Self {
                source: CredentialSource::None,
                present: false,
            },
        }
    }

    /// Resolve from the real environment and the real RAM-disk path.
    pub fn from_host() -> Self {
        let env_value = std::env::var("JULES_API_KEY").ok();
        Self::resolve(env_value.as_deref(), Some(CREDENTIAL_PATH))
    }
}

/// `api_keys.env` parsing: the first line containing `JULES_API_KEY=`, value
/// trimmed and stripped of surrounding double quotes.
pub fn parse_credential_file(contents: &str) -> Option<String> {
    for line in contents.lines() {
        if let Some((_, value)) = line.split_once("JULES_API_KEY=") {
            let value = value.trim().trim_matches('"');
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// A real Jules API client. Not implemented here: `rdr-mcp` owns the tool
/// surface, not outbound integrations.
pub trait JulesTransport {
    fn dispatch(&self, action: &str, repo: &str, prompt: &str) -> Result<String, String>;
}

/// Why a native action could not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeError {
    /// No transport is wired: the honest answer, and the one the Python module
    /// wrongly replaced with a success.
    TransportUnavailable { authenticated: bool },
    /// A transport exists but the API call failed.
    DispatchFailed(String),
}

impl NativeError {
    pub const fn code(&self) -> &'static str {
        match self {
            NativeError::TransportUnavailable { .. } => "unavailable",
            NativeError::DispatchFailed(_) => "dispatch_failed",
        }
    }

    pub fn message(&self) -> String {
        match self {
            NativeError::TransportUnavailable { authenticated } => format!(
                "no in-process Jules transport is wired (credentials {})",
                if *authenticated { "present" } else { "absent" }
            ),
            NativeError::DispatchFailed(detail) => format!("Jules dispatch failed: {detail}"),
        }
    }
}

impl std::fmt::Display for NativeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for NativeError {}

/// One native action attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeAction {
    pub action: String,
    pub repo: String,
    pub prompt: String,
    pub authenticated: bool,
    pub credential_source: CredentialSource,
    pub engine: &'static str,
    /// Transport output on success; never a fabricated string.
    pub detail: Option<String>,
}

/// `execute_jules_action`, with the fabricated success removed.
///
/// Without a transport this returns [`NativeError::TransportUnavailable`], so a
/// caller can report `isError: true` and an explicit reason instead of
/// pretending a session was created.
pub fn execute_jules_action(
    transport: Option<&dyn JulesTransport>,
    credentials: &JulesCredentials,
    action: &str,
    repo: &str,
    prompt: &str,
) -> Result<NativeAction, NativeError> {
    let Some(transport) = transport else {
        return Err(NativeError::TransportUnavailable {
            authenticated: credentials.authenticated(),
        });
    };
    let detail = transport
        .dispatch(action, repo, prompt)
        .map_err(NativeError::DispatchFailed)?;
    Ok(NativeAction {
        action: action.to_string(),
        repo: repo.to_string(),
        prompt: prompt.to_string(),
        authenticated: credentials.authenticated(),
        credential_source: credentials.source,
        engine: "rdr-native-inprocess",
        detail: Some(detail),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn credential_file_parsing_matches_python() {
        let contents = "# generated\nAWS_ACCESS_KEY_ID=AKIA\nJULES_API_KEY= \"abc123\" \nJULES_API_KEY=second\n";
        assert_eq!(parse_credential_file(contents), Some("abc123".to_string()));
        assert_eq!(parse_credential_file("JULES_API_KEY=\n"), None);
        assert_eq!(parse_credential_file("OTHER=1\n"), None);
    }

    #[test]
    fn environment_wins_over_the_file() {
        let dir = std::env::temp_dir().join(format!("rdr-native-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("api_keys.env");
        let mut file = fs::File::create(&path).expect("file");
        writeln!(file, "JULES_API_KEY=fromfile").expect("write");

        let credentials = JulesCredentials::resolve(Some("fromenv"), path.to_str());
        assert_eq!(credentials.source, CredentialSource::Environment);
        assert!(credentials.authenticated());

        let credentials = JulesCredentials::resolve(None, path.to_str());
        assert_eq!(credentials.source, CredentialSource::RamDisk);
        assert!(credentials.authenticated());

        let credentials = JulesCredentials::resolve(Some("  "), None);
        assert_eq!(credentials.source, CredentialSource::None);
        assert!(!credentials.authenticated());

        let _ = fs::remove_dir_all(&dir);
    }

    struct Recording;

    impl JulesTransport for Recording {
        fn dispatch(&self, action: &str, repo: &str, prompt: &str) -> Result<String, String> {
            Ok(format!("{action}/{repo}/{prompt}"))
        }
    }

    struct Failing;

    impl JulesTransport for Failing {
        fn dispatch(&self, _action: &str, _repo: &str, _prompt: &str) -> Result<String, String> {
            Err("401 unauthorized".to_string())
        }
    }

    #[test]
    fn no_transport_is_an_explicit_unavailable_error() {
        let credentials = JulesCredentials::resolve(Some("key"), None);
        let error = execute_jules_action(None, &credentials, "create_session", "o/r", "do it")
            .expect_err("must not claim success");
        assert_eq!(error.code(), "unavailable");
        assert!(error.message().contains("credentials present"));
    }

    #[test]
    fn a_wired_transport_reports_its_own_outcome() {
        let credentials = JulesCredentials::resolve(Some("key"), None);
        let action = execute_jules_action(
            Some(&Recording),
            &credentials,
            "create_session",
            "o/r",
            "do it",
        )
        .expect("dispatch");
        assert_eq!(action.detail.as_deref(), Some("create_session/o/r/do it"));
        assert_eq!(action.engine, "rdr-native-inprocess");
        assert!(action.authenticated);

        let error = execute_jules_action(Some(&Failing), &credentials, "a", "o/r", "p")
            .expect_err("dispatch failure");
        assert_eq!(error.code(), "dispatch_failed");
        assert!(error.message().contains("401"));
    }

    #[test]
    fn credentials_are_never_rendered() {
        let credentials = JulesCredentials::resolve(Some("super-secret"), None);
        let rendered = format!("{credentials:?}");
        assert!(!rendered.contains("super-secret"));
    }
}

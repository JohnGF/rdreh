//! Device resolution, ported from `laya/mcp/device.py`.
//!
//! `LAYA_DEVICE` has the same meaning here as in `rdr-serve`: the value is
//! passed straight to the runtime. [`resolve_device`] is a best-effort label of
//! the *configured preference*, not of the device a loaded checkpoint actually
//! computes on. For the real device read [`agent_device`].
//!
//! Nothing in this module imports a tensor runtime. Accelerator detection is an
//! injected probe, and an unreadable version is `None` rather than a guess.

use std::collections::BTreeMap;

/// Environment variable the runtime honours.
pub const ENV_KEY: &str = "LAYA_DEVICE";

/// Where the reported device label came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceSource {
    /// An explicit `force` argument (tests, callers that already resolved).
    Forced,
    /// `LAYA_DEVICE`.
    Environment,
    /// An accelerator probe reported availability.
    Accelerator,
    /// Nothing else applied.
    Cpu,
}

impl DeviceSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            DeviceSource::Forced => "forced",
            DeviceSource::Environment => "environment",
            DeviceSource::Accelerator => "accelerator",
            DeviceSource::Cpu => "cpu",
        }
    }
}

/// `env_device`: `LAYA_DEVICE` verbatim, or `None` when unset or blank.
pub fn env_device(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// `resolve_device`: the configured preference.
///
/// Priority: explicit `force`, then `LAYA_DEVICE` (lower-cased, as Python
/// does), then `accelerator_available`, then CPU.
pub fn resolve_device(
    force: Option<&str>,
    env: Option<&str>,
    accelerator_available: bool,
) -> (String, DeviceSource) {
    if let Some(force) = force.map(str::trim).filter(|force| !force.is_empty()) {
        return (force.to_string(), DeviceSource::Forced);
    }
    if let Some(value) = env_device(env) {
        return (value.to_lowercase(), DeviceSource::Environment);
    }
    if accelerator_available {
        return ("cuda".to_string(), DeviceSource::Accelerator);
    }
    ("cpu".to_string(), DeviceSource::Cpu)
}

/// `device_report`'s structured payload. Unknown fields stay `None`; the report
/// never invents a version or an availability flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceReport {
    pub device: String,
    pub source: DeviceSource,
    pub torch_version: Option<String>,
    pub cuda_available: bool,
}

impl DeviceReport {
    pub fn new(
        force: Option<&str>,
        env: Option<&str>,
        accelerator_available: bool,
        torch_version: Option<&str>,
    ) -> Self {
        let (device, source) = resolve_device(force, env, accelerator_available);
        Self {
            device,
            source,
            torch_version: torch_version
                .map(str::trim)
                .filter(|version| !version.is_empty())
                .map(str::to_string),
            cuda_available: accelerator_available,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "device": self.device,
            "device_source": self.source.as_str(),
            "torch_cuda": self.cuda_available,
            "torch_version": self.torch_version,
        })
    }
}

/// `agent_device`: the real device a loaded agent computes on, or `None` when
/// it cannot be read. A blank value is unknown, not "cpu".
pub fn agent_device(device: Option<&str>) -> Option<String> {
    device
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// `router_agent`: the loaded agent for `name`.
///
/// Python keys `Router._agents` by the normalised checkpoint name and falls back
/// to the core normaliser for aliased input. The normaliser is a parameter here
/// so this crate does not duplicate `rdr-routing`'s alias table: pass
/// `|name| rdr_routing::policy::normalise_name(name).ok()` from the caller that
/// owns a router.
pub fn checkpoint_device<'a>(
    agents: &'a BTreeMap<String, String>,
    name: &str,
    resolve_alias: impl Fn(&str) -> Option<&'static str>,
) -> Option<&'a String> {
    if let Some(device) = agents.get(name) {
        return Some(device);
    }
    let key = resolve_alias(name)?;
    if key == name {
        return None;
    }
    agents.get(key)
}

/// Advertised metadata for the `rdr_status` tool, whose device block this
/// module produces.
pub fn status_tool_json() -> serde_json::Value {
    serde_json::json!({
        "name": "rdr_status",
        "description": "Report the device actually in use per loaded checkpoint, loaded checkpoints, and versions.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "preload": {
                    "type": "boolean",
                    "description": "Ask the router to preload the default checkpoint."
                }
            },
            "additionalProperties": false
        },
        "annotations": { "readOnlyHint": true }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_device_ignores_blank_values() {
        assert_eq!(env_device(Some("  ")), None);
        assert_eq!(env_device(None), None);
        assert_eq!(env_device(Some(" CUDA ")), Some("CUDA".to_string()));
    }

    #[test]
    fn resolve_priority_is_force_env_accelerator_cpu() {
        assert_eq!(
            resolve_device(Some("mps"), Some("cuda"), true),
            ("mps".to_string(), DeviceSource::Forced)
        );
        assert_eq!(
            resolve_device(None, Some("CUDA"), true),
            ("cuda".to_string(), DeviceSource::Environment)
        );
        assert_eq!(
            resolve_device(None, None, true),
            ("cuda".to_string(), DeviceSource::Accelerator)
        );
        assert_eq!(
            resolve_device(None, Some("   "), false),
            ("cpu".to_string(), DeviceSource::Cpu)
        );
    }

    #[test]
    fn report_never_invents_a_version() {
        let report = DeviceReport::new(None, None, false, None);
        let json = report.to_json();
        assert_eq!(json["device"], "cpu");
        assert_eq!(json["torch_version"], serde_json::Value::Null);
        assert_eq!(json["torch_cuda"], false);
        assert_eq!(json["device_source"], "cpu");
    }

    #[test]
    fn agent_device_blank_is_unknown() {
        assert_eq!(agent_device(Some("")), None);
        assert_eq!(agent_device(Some(" cuda:0 ")), Some("cuda:0".to_string()));
    }

    #[test]
    fn checkpoint_lookup_uses_the_injected_normaliser() {
        let mut agents = BTreeMap::new();
        agents.insert("multilingual".to_string(), "cuda:0".to_string());
        agents.insert("english".to_string(), "cpu".to_string());

        assert_eq!(
            checkpoint_device(&agents, "english", |_| None),
            Some(&"cpu".to_string())
        );
        assert_eq!(checkpoint_device(&agents, "multi", |_| None), None);
        assert_eq!(
            checkpoint_device(&agents, "multi", |name| (name == "multi")
                .then_some("multilingual")),
            Some(&"cuda:0".to_string())
        );
        // A normaliser that returns the same key must not recurse or match.
        assert_eq!(checkpoint_device(&agents, "multi", |_| Some("multi")), None);
    }
}

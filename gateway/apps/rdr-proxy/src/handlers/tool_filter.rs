//! Proxy-side tool filtering with sticky state per client/session/workspace.
//!
//! The MCP protocol does not carry session or agent identity, so an MCP server
//! cannot give an orchestrator and its subagents different tool lists in the
//! same workspace. The proxy sees the model request's `tools` array, so it is
//! the right place to prune it. The set is sticky per conversation: categories
//! are only added when a new domain appears, never removed turn by turn. That
//! keeps the provider prompt prefix stable.

use crate::prelude::*;
use rdr_gateway::tool_category_map;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_STICKY_ENTRIES: usize = 2048;
const STICKY_EXPIRY_HOURS: u64 = 24;

/// Routing tools are hidden in dynamic MCP mode; keep the same shape here.
const HIDDEN_TOOLS: [&str; 2] = ["rdr_dispatch", "rdr_shortlist"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolFilterMode {
    Off,
    Shadow,
    Enforce,
}

impl std::str::FromStr for ToolFilterMode {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "on" | "enforce" => Ok(Self::Enforce),
            _ => Ok(Self::Shadow),
        }
    }
}

#[derive(Clone)]
struct StickyEntry {
    categories: BTreeSet<String>,
    last_seen: Instant,
    last_dropped_count: usize,
}

#[derive(Clone)]
pub(crate) struct ToolFilterState {
    mode: ToolFilterMode,
    sticky: Arc<Mutex<HashMap<String, StickyEntry>>>,
}

impl ToolFilterState {
    pub(crate) fn new() -> Self {
        let mode = std::env::var("LAYA_TOOL_FILTER")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(ToolFilterMode::Shadow);
        Self::with_mode(mode)
    }

    fn with_mode(mode: ToolFilterMode) -> Self {
        Self {
            mode,
            sticky: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Compute (and in enforce mode apply) the filtered tool set.
    ///
    /// Returns `None` when the mode is off or the request declares no tools.
    pub(crate) fn apply(
        &self,
        headers: &HeaderMap,
        prompt: &str,
        payload: &mut Value,
    ) -> Option<FilterOutcome> {
        if self.mode == ToolFilterMode::Off {
            return None;
        }

        // No tools means there is nothing to filter and no reason to create
        // sticky state for this conversation.
        let tools = payload.get("tools").and_then(|v| v.as_array()).cloned()?;

        let identity = Identity::from_headers(headers);
        let key = identity.key();
        let candidate = candidate_categories(prompt);
        let now = Instant::now();

        let (active, added, is_new_key) = {
            let mut sticky = self.sticky.lock().unwrap();
            sticky.retain(|_, entry| {
                entry.last_seen.elapsed() <= Duration::from_secs(STICKY_EXPIRY_HOURS * 3600)
            });

            let is_new_key = !sticky.contains_key(&key);
            let entry = sticky.entry(key.clone()).or_insert_with(|| StickyEntry {
                categories: BTreeSet::new(),
                last_seen: now,
                last_dropped_count: 0,
            });

            let mut added = Vec::new();
            for category in candidate {
                if entry.categories.insert(category.clone()) {
                    added.push(category);
                }
            }
            entry.categories.insert("core".to_string());
            entry.last_seen = now;

            let active = entry.categories.clone();
            evict_oldest_if_needed(&mut sticky, now);
            (active, added, is_new_key)
        };

        let category_map = tool_category_map();
        let mut kept = 0usize;
        let mut dropped = Vec::new();
        let mut filtered = Vec::with_capacity(tools.len());

        for tool in &tools {
            let name = tool_name(tool);
            if name.is_empty() {
                filtered.push(tool.clone());
                kept += 1;
                continue;
            }

            if hidden_base(name).is_some() {
                dropped.push(name.to_string());
                continue;
            }

            match match_known_tool(name, category_map) {
                Some((_, category)) if active.contains(category) => {
                    filtered.push(tool.clone());
                    kept += 1;
                }
                Some(_) => {
                    dropped.push(name.to_string());
                }
                None => {
                    filtered.push(tool.clone());
                    kept += 1;
                }
            }
        }

        let dropped_changed = {
            let mut sticky = self.sticky.lock().unwrap();
            sticky.get_mut(&key).is_some_and(|entry| {
                let changed = entry.last_dropped_count != dropped.len();
                entry.last_dropped_count = dropped.len();
                changed
            })
        };

        if is_new_key || !added.is_empty() || dropped_changed {
            let preview: Vec<&str> = dropped.iter().take(12).map(String::as_str).collect();
            info!(
                target: "rdr_tool_filter",
                client = %identity.client,
                session = %identity.session,
                workspace = %identity.workspace,
                project = %identity.project,
                parent_session = %identity.parent,
                key = %key,
                mode = ?self.mode,
                added = ?added,
                active = ?active,
                kept = kept,
                dropped_count = dropped.len(),
                dropped_preview = ?preview,
                "tool filter decision"
            );
        }

        if self.mode == ToolFilterMode::Enforce {
            if let Some(object) = payload.as_object_mut() {
                object.insert("tools".to_string(), Value::Array(filtered));
            }
        }

        Some(FilterOutcome {
            mode: self.mode,
            active,
            added,
            kept,
            dropped,
        })
    }
}

#[allow(dead_code)]
pub(crate) struct FilterOutcome {
    pub(crate) mode: ToolFilterMode,
    pub(crate) active: BTreeSet<String>,
    pub(crate) added: Vec<String>,
    pub(crate) kept: usize,
    pub(crate) dropped: Vec<String>,
}

struct Identity {
    client: String,
    session: String,
    workspace: String,
    project: String,
    parent: String,
}

impl Identity {
    fn from_headers(headers: &HeaderMap) -> Self {
        let session = header(headers, "x-opencode-session-id")
            .or_else(|| header(headers, "x-request-id"))
            .unwrap_or("anon");
        let workspace = header(headers, "x-opencode-directory").unwrap_or("unknown");
        let project = header(headers, "x-opencode-project").unwrap_or("unknown");
        let parent = header(headers, "x-opencode-parent-session-id").unwrap_or("-");

        let client = header(headers, "x-opencode-client").unwrap_or_else(|| {
            if headers.contains_key("anthropic-version") || headers.contains_key("x-api-key") {
                "claude"
            } else {
                "openai"
            }
        });

        Self {
            client: sanitize(client),
            session: sanitize(session),
            workspace: sanitize(workspace),
            project: sanitize(project),
            parent: sanitize(parent),
        }
    }

    /// Session IDs are the isolation unit. OpenCode creates a distinct session
    /// for each subagent and carries the parent in a separate header, so two
    /// agents in the same workspace do not share sticky state.
    fn key(&self) -> String {
        format!(
            "{}|{}|{}|{}",
            self.client, self.project, self.workspace, self.session
        )
    }
}

/// Short human label for a request's conversation, e.g. `opencode/laya` or `pi`.
pub(crate) fn display_label(headers: &HeaderMap) -> String {
    let id = Identity::from_headers(headers);
    let client = match header(headers, "x-opencode-client") {
        Some(_) => id.client,
        None => crate::handlers::prompt_path::client_name(headers),
    };
    let dir = id.workspace.rsplit('/').find(|s| !s.is_empty()).unwrap_or("");
    if dir.is_empty() || dir == "unknown" {
        client
    } else {
        format!("{}/{}", client, dir)
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| if c == '|' { '_' } else { c })
        .collect()
}

fn candidate_categories(prompt: &str) -> Vec<String> {
    let mut categories = filter_tools_by_prompt(prompt);
    categories.push("core".to_string());
    categories
}

fn evict_oldest_if_needed(sticky: &mut HashMap<String, StickyEntry>, now: Instant) {
    while sticky.len() > MAX_STICKY_ENTRIES {
        let Some(oldest) = sticky
            .iter()
            .min_by_key(|(_, entry)| now.saturating_duration_since(entry.last_seen))
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        sticky.remove(&oldest);
    }
}

fn tool_name(tool: &Value) -> &str {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool.get("name"))
        .and_then(|name| name.as_str())
        .unwrap_or("")
}

/// Recognize a hidden routing tool by exact or namespaced name.
fn hidden_base(name: &str) -> Option<&'static str> {
    for base in HIDDEN_TOOLS {
        if name == base {
            return Some(base);
        }
        if name.len() > base.len()
            && name.ends_with(base)
            && matches!(
                name.as_bytes()[name.len() - base.len() - 1],
                b'_' | b'.' | b':' | b'-'
            )
        {
            return Some(base);
        }
    }
    None
}

/// Match an exact tool name or a namespaced spelling such as `rdr_predict`,
/// `rdr_rdr_predict`, or `mcp__rdr__rdr_predict`. Unknown names stay
/// untouched: they belong to the client, not to Laya MCP.
fn match_known_tool<'a>(
    name: &'a str,
    category_map: &'a HashMap<String, &'static str>,
) -> Option<(&'a str, &'static str)> {
    if let Some(category) = category_map.get(name) {
        return Some((name, *category));
    }

    for (base, category) in category_map {
        if name.len() <= base.len() || !name.ends_with(base.as_str()) {
            continue;
        }
        let separator = name.as_bytes()[name.len() - base.len() - 1];
        if matches!(separator, b'_' | b'.' | b':' | b'-') {
            return Some((base.as_str(), *category));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shadow() -> ToolFilterState {
        ToolFilterState::with_mode(ToolFilterMode::Shadow)
    }

    fn enforce() -> ToolFilterState {
        ToolFilterState::with_mode(ToolFilterMode::Enforce)
    }

    fn headers(id: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", id.parse().unwrap());
        headers
    }

    fn opencode_headers(session: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-opencode-session-id", session.parse().unwrap());
        headers.insert("x-opencode-client", "cli".parse().unwrap());
        headers.insert("x-opencode-project", "project-a".parse().unwrap());
        headers.insert(
            "x-opencode-directory",
            "/tmp/tool-filter-test".parse().unwrap(),
        );
        headers
    }

    fn tool_names(payload: &Value) -> Vec<&str> {
        payload["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(tool_name)
            .collect()
    }

    fn first_tool_in_category(category: &str) -> Option<String> {
        tool_category_map()
            .iter()
            .find(|(_, known)| **known == category)
            .map(|(name, _)| name.clone())
    }

    #[test]
    fn exact_and_namespaced_tools_are_known() {
        let state = shadow();
        let mut payload = json!({"tools": [
            {"name": "rdr_predict"},
            {"function": {"name": "rdr_rdr_predict"}},
            {"function": {"name": "mcp__rdr__rdr_predict"}},
            {"name": "client_native_tool"}
        ]});

        let outcome = state
            .apply(&headers("namespaced"), "hello", &mut payload)
            .unwrap();

        assert_eq!(outcome.kept, 4);
        assert!(outcome.dropped.is_empty());
        assert!(outcome.active.contains("core"));
    }

    #[test]
    fn hidden_tools_are_dropped_even_when_namespaced() {
        let state = shadow();
        let mut payload = json!({"tools": [
            {"name": "rdr_dispatch"},
            {"function": {"name": "mcp__rdr__rdr_shortlist"}},
            {"name": "rdr_status"}
        ]});

        let outcome = state
            .apply(&headers("hidden"), "status", &mut payload)
            .unwrap();

        assert_eq!(outcome.kept, 1);
        assert_eq!(outcome.dropped.len(), 2);
    }

    #[test]
    fn unknown_tools_are_preserved() {
        let state = shadow();
        let mut payload = json!({"tools": [{"name": "unknown_tool"}]});

        let outcome = state
            .apply(&headers("unknown"), "hello", &mut payload)
            .unwrap();

        assert_eq!(outcome.kept, 1);
        assert!(outcome.dropped.is_empty());
    }

    #[test]
    fn core_tools_are_always_kept() {
        let state = shadow();
        let mut payload = json!({"tools": [{"name": "rdr_status"}, {"name": "rdr_predict"}]});

        let outcome = state
            .apply(&headers("core"), "hello", &mut payload)
            .unwrap();

        assert!(outcome.active.contains("core"));
        assert_eq!(outcome.kept, 2);
        assert!(outcome.dropped.is_empty());
    }

    #[test]
    fn sticky_categories_are_union_across_turns() {
        let state = shadow();
        let headers = opencode_headers("sticky-session");

        let mut first = json!({"tools": [{"name": "rdr_status"}]});
        let first_outcome = state.apply(&headers, "deploy to AWS", &mut first).unwrap();
        assert!(first_outcome.active.contains("cloud"));

        let mut second = json!({"tools": [{"name": "rdr_status"}]});
        let second_outcome = state
            .apply(&headers, "write a linkedin post", &mut second)
            .unwrap();

        assert!(second_outcome.active.contains("cloud"));
        assert!(second_outcome.active.contains("marketing"));
        assert!(second_outcome.active.contains("core"));
    }

    #[test]
    fn sessions_in_the_same_workspace_are_isolated() {
        let state = shadow();

        let mut cloud = json!({"tools": [{"name": "rdr_status"}]});
        let cloud_outcome = state
            .apply(
                &opencode_headers("cloud-session"),
                "deploy to AWS",
                &mut cloud,
            )
            .unwrap();
        assert!(cloud_outcome.active.contains("cloud"));

        let mut social = json!({"tools": [{"name": "rdr_status"}]});
        let social_outcome = state
            .apply(
                &opencode_headers("social-session"),
                "write a linkedin post",
                &mut social,
            )
            .unwrap();

        assert!(social_outcome.active.contains("marketing"));
        assert!(!social_outcome.active.contains("cloud"));
    }

    #[test]
    fn shadow_mode_does_not_mutate_the_payload() {
        let state = shadow();
        let original = json!({"tools": [{"name": "rdr_status"}]});
        let mut payload = original.clone();

        state
            .apply(&headers("shadow"), "status", &mut payload)
            .unwrap();

        assert_eq!(payload, original);
    }

    #[test]
    fn enforce_mode_removes_tools_outside_the_active_set() {
        let Some(kicad_tool) = first_tool_in_category("kicad") else {
            return;
        };
        let state = enforce();
        let mut payload = json!({"tools": [
            {"name": "rdr_status"},
            {"name": kicad_tool.clone()}
        ]});

        let outcome = state
            .apply(&headers("enforce"), "hello", &mut payload)
            .unwrap();

        assert_eq!(outcome.mode, ToolFilterMode::Enforce);
        assert_eq!(outcome.dropped, vec![kicad_tool.clone()]);
        assert_eq!(tool_names(&payload), vec!["rdr_status"]);
    }

    #[test]
    fn kicad_edit_tools_stay_out_when_only_kicad_is_active() {
        let Some(edit_tool) = first_tool_in_category("kicad_edit") else {
            return;
        };
        let state = shadow();
        let mut payload = json!({"tools": [
            {"name": "rdr_status"},
            {"name": edit_tool.clone()}
        ]});

        let outcome = state
            .apply(&headers("kicad-only"), "check schematic", &mut payload)
            .unwrap();

        assert!(outcome.active.contains("kicad"));
        assert!(!outcome.active.contains("kicad_edit"));
        assert_eq!(outcome.dropped, vec![edit_tool]);
    }

    #[test]
    fn requests_without_tools_are_a_noop() {
        let state = shadow();
        let mut payload = json!({"model": "auto"});

        assert!(state
            .apply(&headers("no-tools"), "hello", &mut payload)
            .is_none());
        assert_eq!(payload, json!({"model": "auto"}));
    }

    #[test]
    fn off_mode_is_a_noop() {
        let state = ToolFilterState::with_mode(ToolFilterMode::Off);
        let original = json!({"tools": [{"name": "rdr_status"}]});
        let mut payload = original.clone();

        assert!(state
            .apply(&headers("off"), "status", &mut payload)
            .is_none());
        assert_eq!(payload, original);
    }
}

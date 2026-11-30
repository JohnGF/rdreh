//! Meta surface: a fixed tools block that finds and calls the rest.
//!
//! With `LAYA_MCP_SURFACE=meta` the gateway advertises the core `rdr_*` tools
//! plus `rdr_search_tools`, `rdr_describe_tool` and `rdr_call_tool`, and
//! never changes that list. Downstream tools are reached through search, so a
//! topic switch costs no prompt-cache miss and clients that ignore
//! `notifications/tools/list_changed` still see every tool.
//!
//! This module is definitions and ranking only; the index is assembled in
//! [`crate::multiplexer`], which knows the ceiling and the children.

use serde_json::{Value, json};

pub const SEARCH: &str = "rdr_search_tools";
pub const DESCRIBE: &str = "rdr_describe_tool";
pub const CALL: &str = "rdr_call_tool";

/// Default and maximum number of search hits returned.
const DEFAULT_LIMIT: usize = 8;
const MAX_LIMIT: usize = 25;
/// Description characters shown per hit; `rdr_describe_tool` has the rest.
const HIT_DESCRIPTION_CHARS: usize = 160;

/// Whether the gateway serves the fixed meta surface instead of rotating categories.
pub fn enabled() -> bool {
    std::env::var("LAYA_MCP_SURFACE").is_ok_and(|v| v.trim().eq_ignore_ascii_case("meta"))
}

pub fn tools_json() -> Vec<Value> {
    vec![
        json!({
            "name": SEARCH,
            "description": "Find tools on the Laya gateway (KiCad, reverse engineering, Jules, LinkedIn, cloud wrappers, hub wrappers, video) by keywords. Returns tool names with one-line descriptions; call rdr_describe_tool for the input schema, then rdr_call_tool to run it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "What the tool should do, e.g. 'run DRC on a board' or 'decompile function'" },
                    "category": { "type": "string", "description": "Optional: restrict to one category (kicad, kicad_edit, rea, jules, marketing, cloud, hub, video)" },
                    "limit": { "type": "integer", "description": "Maximum hits (default 8, max 25)" }
                },
                "required": ["query"]
            }
        }),
        json!({
            "name": DESCRIBE,
            "description": "Full definition (description and inputSchema) of a tool found with rdr_search_tools.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": { "type": "string", "description": "Exact tool name" } },
                "required": ["name"]
            }
        }),
        json!({
            "name": CALL,
            "description": "Run a tool found with rdr_search_tools. Mutating KiCad tools need rdr_filter_tools with categories ['kicad_edit'] first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Exact tool name" },
                    "arguments": { "type": "object", "description": "Arguments matching the tool's inputSchema" }
                },
                "required": ["name"]
            }
        }),
    ]
}

/// One searchable tool: its definition, category, and the category a call needs
/// on top (`kicad_edit` for mutating KiCad tools).
#[derive(Clone, Debug)]
pub struct IndexedTool {
    pub tool: Value,
    pub category: String,
    pub requires: Option<&'static str>,
}

impl IndexedTool {
    pub fn name(&self) -> &str {
        self.tool.get("name").and_then(Value::as_str).unwrap_or("")
    }

    fn description(&self) -> &str {
        self.tool.get("description").and_then(Value::as_str).unwrap_or("")
    }
}

/// Lowercase words, with snake_case and kebab-case names split apart.
fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() > 1)
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Name hits weigh more than description hits; a prefix match (`decompil`
/// against `decompile`) counts for less than a whole word.
fn score(tool: &IndexedTool, query: &[String]) -> u32 {
    let name = tokens(tool.name());
    let desc = tokens(tool.description());
    let mut total = 0;
    for q in query {
        let hit = |words: &[String], whole: u32, prefix: u32| {
            if words.iter().any(|w| w == q) {
                whole
            } else if q.len() >= 4 && words.iter().any(|w| w.starts_with(q.as_str()) || q.starts_with(w.as_str()) && w.len() >= 4) {
                prefix
            } else {
                0
            }
        };
        total += hit(&name, 6, 3).max(hit(&desc, 2, 1));
    }
    total
}

/// Best matches for `query`, highest score first, ties broken by name so the
/// same query always returns the same text.
pub fn search<'a>(index: &'a [IndexedTool], query: &str, limit: Option<u64>) -> Vec<&'a IndexedTool> {
    let q = tokens(query);
    let limit = limit.map_or(DEFAULT_LIMIT, |l| (l as usize).clamp(1, MAX_LIMIT));
    let mut hits: Vec<(u32, &IndexedTool)> = index
        .iter()
        .map(|t| (score(t, &q), t))
        .filter(|(s, _)| *s > 0)
        .collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name().cmp(b.1.name())));
    hits.into_iter().take(limit).map(|(_, t)| t).collect()
}

/// Search hits as compact text lines for the model.
pub fn render_hits(hits: &[&IndexedTool], query: &str) -> String {
    if hits.is_empty() {
        return format!(
            "No tools matched '{query}'. Try other keywords, or pass a category (kicad, rea, jules, marketing, cloud, hub, video)."
        );
    }
    let mut out = format!("{} tool(s) for '{query}':", hits.len());
    for t in hits {
        let desc = t.description().lines().next().unwrap_or("");
        let desc = crate::gating::safe_head(desc, HIT_DESCRIPTION_CHARS);
        out.push_str(&format!("\n- {} [{}] {}", t.name(), t.category, desc));
        if let Some(req) = t.requires {
            out.push_str(&format!(" (needs {req})"));
        }
    }
    out.push_str("\nNext: rdr_describe_tool for the schema, then rdr_call_tool.");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, desc: &str, cat: &str) -> IndexedTool {
        IndexedTool { tool: json!({ "name": name, "description": desc }), category: cat.into(), requires: None }
    }

    #[test]
    fn name_hits_outrank_description_hits_and_order_is_stable() {
        let index = vec![
            tool("open_binary", "Open a binary for analysis", "rea"),
            tool("run_drc", "Run design rule check on a board", "kicad"),
            tool("get_board_info", "Board summary; can run checks", "kicad"),
        ];
        let hits = search(&index, "run drc board", None);
        assert_eq!(hits[0].name(), "run_drc");
        let again: Vec<_> = search(&index, "run drc board", None).iter().map(|t| t.name().to_string()).collect();
        assert_eq!(again, hits.iter().map(|t| t.name().to_string()).collect::<Vec<_>>());
    }

    #[test]
    fn prefixes_match_and_misses_are_dropped() {
        let index = vec![tool("procedure_pseudo_code", "Decompile a procedure to pseudocode", "rea"), tool("li_post", "Post", "marketing")];
        let hits = search(&index, "decompil", None);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name(), "procedure_pseudo_code");
    }
}

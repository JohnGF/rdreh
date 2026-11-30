//! Keyword and size rules for the routing tier: the zero-cost alternative to
//! the embedded classifier.
//!
//! An idle GPU takes ~250 ms to wake for one classifier pass, and most turns
//! only choose between two cheap tiers. These rules return the same tiers as
//! [`TierGate::decide`](super::neural::TierGate::decide) (`free`, `normal`,
//! `brain`; never `heavy`), so the proxy can log both side by side and later
//! route on whichever proves better.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tracing::{info, warn};

/// A tier and the rule that chose it, for the shadow log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleTier {
    pub tier: &'static str,
    pub why: &'static str,
}

/// Words and stems that mark multi-step reasoning or design work.
const HARD_STEMS: &[&str] = &[
    "architect", "concurren", "deadlock", "algorithm", "optimi", "migrat", "rewrite", "vulnerab", "distributed",
    "consensus", "tradeoff", "invariant", "proof", "prove",
];
const HARD_PHRASES: &[&str] = &[
    "system design", "design a ", "design the ", "race condition", "thread-safe", "lock-free", "root cause",
    "memory leak", "multi-file", "across the codebase", "entire codebase", "whole repo", "security audit",
    "trade-off", "step by step", "from scratch",
];
/// Verbs that ask for repository changes.
const EDIT_WORDS: &[&str] = &[
    "fix", "implement", "add", "refactor", "write", "create", "update", "change", "remove", "delete", "rename",
    "replace", "build", "make", "move", "patch", "edit", "convert", "port", "wire", "bump", "test", "debug",
    "configure", "setup", "install", "deploy", "integrate", "migrate",
];
/// Edits small enough for the free tier when the whole ask is short.
const TRIVIAL_WORDS: &[&str] = &["typo", "typos", "rename", "bump", "comment", "comments", "whitespace", "format", "lint"];
/// First words of an informational request.
const QUESTION_STARTS: &[&str] = &[
    "what", "what's", "whats", "why", "how", "where", "which", "who", "when", "is", "are", "does", "do", "did",
    "can", "could", "should", "would", "explain", "describe", "summarize", "summarise", "tell", "show", "list",
    "compare",
];

/// Prompts at least this long with one hard signal escalate.
const LONG_PROMPT: usize = 1500;
/// Matches the classifier gate's short-prompt escape hatch.
const SHORT_PROMPT: usize = 250;

/// The word lists and size thresholds the rules run on.
///
/// Defaults are the lists above. A TOML file at `LAYA_RULES_FILE` (default
/// `$XDG_CONFIG_HOME/laya/rules.toml`) replaces any field it sets; a missing
/// field keeps its default. `rdr-classify --dump-rules` writes a starting
/// file and `rdr-classify --replay` scores an edit against the shadow log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuleSet {
    pub hard_stems: Vec<String>,
    pub hard_phrases: Vec<String>,
    pub edit_words: Vec<String>,
    pub trivial_words: Vec<String>,
    pub question_starts: Vec<String>,
    pub long_prompt: usize,
    pub short_prompt: usize,
}

impl Default for RuleSet {
    fn default() -> Self {
        let owned = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
        Self {
            hard_stems: owned(HARD_STEMS),
            hard_phrases: owned(HARD_PHRASES),
            edit_words: owned(EDIT_WORDS),
            trivial_words: owned(TRIVIAL_WORDS),
            question_starts: owned(QUESTION_STARTS),
            long_prompt: LONG_PROMPT,
            short_prompt: SHORT_PROMPT,
        }
    }
}

impl RuleSet {
    /// Parses a rules file; entries are lowercased to match the lowercased prompt.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let mut set: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        for list in [
            &mut set.hard_stems,
            &mut set.hard_phrases,
            &mut set.edit_words,
            &mut set.trivial_words,
            &mut set.question_starts,
        ] {
            for w in list.iter_mut() {
                *w = w.to_lowercase();
            }
        }
        Ok(set)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_toml(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    /// Picks a tier from the prompt's wording and length.
    pub fn tier(&self, prompt: &str) -> RuleTier {
        self.tier_with_len(prompt, None)
    }

    /// As [`tier`](Self::tier), with the length taken from `len` when the text
    /// is only the head of the prompt (the shadow log keeps 1000 characters).
    pub fn tier_with_len(&self, prompt: &str, len: Option<usize>) -> RuleTier {
        let lower = prompt.trim().to_lowercase();
        let words: Vec<&str> = lower
            .split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-'))
            .filter(|w| !w.is_empty())
            .collect();
        let len = len.unwrap_or(lower.len());
        let has = |list: &[String], w: &str| list.iter().any(|x| x == w);

        let hard = self.hard_stems.iter().filter(|s| words.iter().any(|w| w.starts_with(s.as_str()))).count()
            + self.hard_phrases.iter().filter(|p| lower.contains(p.as_str())).count();
        if hard >= 2 || (hard == 1 && len >= self.long_prompt) {
            return RuleTier { tier: "brain", why: "hard-signals" };
        }

        let edit = words.iter().any(|w| has(&self.edit_words, w));
        let question = words.first().is_some_and(|w| has(&self.question_starts, w)) || lower.ends_with('?');
        if question && !edit {
            return RuleTier { tier: "free", why: "question" };
        }
        let short = len < self.short_prompt && hard == 0;
        if short && words.iter().any(|w| has(&self.trivial_words, w)) {
            return RuleTier { tier: "free", why: "trivial-edit" };
        }
        if edit {
            return RuleTier { tier: "normal", why: "edit" };
        }
        if short {
            return RuleTier { tier: "free", why: "short" };
        }
        RuleTier { tier: "normal", why: "default" }
    }
}

/// `LAYA_RULES_FILE`, else `$XDG_CONFIG_HOME/laya/rules.toml` (`~/.config` fallback).
pub fn rules_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LAYA_RULES_FILE") {
        return (!p.is_empty()).then(|| p.into());
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("laya/rules.toml"))
}

/// The rules the process routes with, read once from [`rules_path`]. A missing
/// file means the defaults; an unreadable one is logged and also falls back.
pub fn active() -> &'static RuleSet {
    static ACTIVE: OnceLock<RuleSet> = OnceLock::new();
    ACTIVE.get_or_init(|| match rules_path() {
        Some(path) if path.exists() => match RuleSet::load(&path) {
            Ok(set) => {
                info!("tier rules: loaded {}", path.display());
                set
            }
            Err(e) => {
                warn!("tier rules: {e}; using the built-in rules");
                RuleSet::default()
            }
        },
        _ => RuleSet::default(),
    })
}

/// Picks a tier with the [`active`] rules.
pub fn rule_tier(prompt: &str) -> RuleTier {
    active().tier(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The built-in rules, so a local rules.toml cannot change the outcome.
    fn rule_tier(p: &str) -> RuleTier {
        RuleSet::default().tier(p)
    }

    fn tier(p: &str) -> &'static str {
        rule_tier(p).tier
    }

    #[test]
    fn questions_and_short_asks_are_free() {
        assert_eq!(tier("what does sanitize_history do?"), "free");
        assert_eq!(tier("Explain how the circuit breaker picks a cooldown"), "free");
        assert_eq!(tier("fix the typo in main.rs"), "free", "trivial short edits ride the free tier");
        assert_eq!(tier(""), "free");
    }

    #[test]
    fn edits_are_normal() {
        assert_eq!(tier("add pagination to the list endpoint and update the tests"), "normal");
        assert_eq!(tier("debug why the websocket disconnects after 30 seconds"), "normal");
        let log = "error[E0308]: mismatched types in crates/rdr-gateway/src/routing/mod.rs\n".repeat(4);
        let ask = format!("Add a --gap option to the bench so it sleeps between passes.\n{log}");
        assert!(ask.len() >= SHORT_PROMPT);
        assert_eq!(rule_tier(&ask), RuleTier { tier: "normal", why: "edit" });
        let question = format!("how do I fix the failing parser test? it started after the bump\n{log}");
        assert_eq!(tier(&question), "normal", "a question that asks for an edit is work");
    }

    #[test]
    fn design_and_reasoning_work_is_brain() {
        assert_eq!(tier("design a lock-free queue for the stream fan-out"), "brain");
        assert_eq!(tier("find the root cause of this deadlock in the session tracker"), "brain");
        let long = format!("refactor the multi-file router. {}", "context line\n".repeat(200));
        assert_eq!(tier(&long), "brain", "one hard signal escalates on a long prompt");
        assert_eq!(tier("refactor the multi-file router"), "normal", "one hard signal on a short prompt does not");
    }

    #[test]
    fn substrings_inside_words_do_not_count() {
        // "prefix" contains "fix", "address" contains "add"; neither is an edit verb.
        assert_eq!(rule_tier("why is the prefix address different here").why, "question");
    }

    #[test]
    fn a_rules_file_overrides_only_the_fields_it_sets() {
        let set = RuleSet::from_toml("edit_words = [\"Polish\"]\nshort_prompt = 10").unwrap();
        assert_eq!(set.edit_words, vec!["polish"], "entries are lowercased");
        assert_eq!(set.hard_stems, RuleSet::default().hard_stems);
        assert_eq!(set.tier("polish the readme intro").why, "edit");
        assert_eq!(set.tier("fix it").why, "short", "fix is no longer an edit word");
        assert!(RuleSet::from_toml("edit_wrds = []").is_err(), "typos in field names are rejected");
    }

    #[test]
    fn the_dump_round_trips() {
        let set = RuleSet::default();
        assert_eq!(RuleSet::from_toml(&set.to_toml()).unwrap(), set);
    }

    #[test]
    fn a_logged_length_stands_in_for_the_cut_text() {
        let set = RuleSet::default();
        assert_eq!(set.tier("refactor the multi-file router").tier, "normal");
        assert_eq!(set.tier_with_len("refactor the multi-file router", Some(5000)).tier, "brain");
    }
}

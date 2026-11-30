//! Tier routing contract tests.
//!
//! `auto` requests are tiered by the embedded System 1 model, then resolved to
//! concrete backends by the model roster (`routing::free_pool`): the tier asks
//! for a class (lite / standard / reasoning), never a brand. These tests pin
//! that second half: the mapping from a tier decision to a backend.
//!
//! They are deliberately network-free and credential-hermetic so they run in CI
//! without a live gateway. What they protect against is the failure mode where
//! every request silently degrades to the `normal` workhorse (or the `_ =>`
//! offline catch-all) and nothing in the test suite notices.

use rdr_gateway::providers::{resolve_explicit_model, BackendTarget};
use rdr_gateway::routing::resolve_tier_backend;
use std::collections::HashMap;

/// Route against the built-in roster, never the developer's own
/// `~/.config/laya/models.toml` or rdr-sync's discovered models. The roster
/// is loaded once per process, so this must run before the first lookup;
/// every credential helper below calls it.
fn hermetic() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("LAYA_MODELS_FILE", "/nonexistent/rdr-test-models.toml");
        std::env::set_var("LAYA_FREE_POOL_DISCOVERED", "");
    });
}

fn empty_creds() -> HashMap<String, String> {
    hermetic();
    HashMap::new()
}

fn deepseek_only() -> HashMap<String, String> {
    let mut c = empty_creds();
    c.insert("DEEPSEEK_API_KEY".into(), "sk-test-deepseek".into());
    c
}

fn gemini_only() -> HashMap<String, String> {
    let mut c = empty_creds();
    c.insert("GEMINI_API_KEY".into(), "sk-test-gemini".into());
    c
}

fn gemini_paid_and_deepseek() -> HashMap<String, String> {
    let mut c = deepseek_only();
    c.insert("GEMINI_API_KEY_PAID".into(), "sk-test-gemini-paid".into());
    c
}

/// A backend must always be a real, dispatchable target: never empty strings
/// and never an unbounded provider name that indicates a stub.
fn assert_dispatchable(target: &BackendTarget, ctx: &str) {
    assert!(!target.url.is_empty(), "{}: url must be set", ctx);
    assert!(!target.model.is_empty(), "{}: model must be set", ctx);
    assert!(!target.provider.is_empty(), "{}: provider must be set", ctx);
    assert!(
        target.url.starts_with("http"),
        "{}: url should be absolute, got '{}'",
        ctx,
        target.url
    );
}

// ---------------------------------------------------------------------------
// Class over brand: what replaced the hardcoded workhorse heuristics.
// ---------------------------------------------------------------------------

#[test]
fn normal_tier_prefers_free_over_a_higher_ranked_paid_key() {
    // Both Gemini keys: the free one must lead, not the billable Student Grant.
    let mut creds = gemini_paid_and_deepseek();
    creds.insert("GEMINI_API_KEY".into(), "sk-test-gemini-free".into());
    let target = resolve_tier_backend("normal", &creds, 4_000, "what does this function do");
    assert_dispatchable(&target, "normal");
    assert_eq!(target.model, "gemini-3.5-flash", "free tier must land on the free Gemini engine");
    assert!(!target.name.contains("Student Grant"), "picked a paid backend: '{}'", target.name);
}

#[test]
fn free_tier_falls_back_to_paid_only_when_nothing_free_exists() {
    // Only a DeepSeek key: no free model of any class, so the paid standard
    // model serves rather than offline.
    let target = resolve_tier_backend("free", &deepseek_only(), 4_000, "what does this function do");
    assert_dispatchable(&target, "free-fallthrough");
    assert_eq!(target.model, "deepseek-chat");
}

#[test]
fn reasoning_tiers_use_any_providers_reasoning_model() {
    // Mistral alone serves brain and heavy with its own reasoning models.
    let mut creds = empty_creds();
    creds.insert("MISTRAL_API_KEY".into(), "sk-test-mistral".into());
    assert_eq!(resolve_tier_backend("brain", &creds, 8_000, "").model, "mistral-large-4");
    assert_eq!(resolve_tier_backend("heavy", &creds, 8_000, "").model, "mistral-large-4");
    assert_eq!(resolve_tier_backend("free", &creds, 1_000, "").model, "ministral-8b-latest");
    assert_eq!(resolve_tier_backend("normal", &creds, 1_000, "").model, "mistral-small-latest");
}

// ---------------------------------------------------------------------------
// Tier -> backend resolution.
// ---------------------------------------------------------------------------

#[test]
fn brain_tier_resolves_to_r1_reasoner() {
    let creds = gemini_paid_and_deepseek();
    let target = resolve_tier_backend("brain", &creds, 8_000, "deduce the closed form");
    assert_dispatchable(&target, "brain");
    assert_eq!(
        target.model, "deepseek-reasoner",
        "brain tier must dispatch to R1, got '{}'",
        target.model
    );
}

#[test]
fn brain_tier_degrades_to_normal_when_r1_key_missing() {
    // Without a DeepSeek key the brain tier must fall back to the normal
    // workhorse, not to offline.
    let creds = gemini_only();
    let target = resolve_tier_backend("brain", &creds, 8_000, "deduce the closed form");
    assert_dispatchable(&target, "brain-degraded");
    assert_ne!(target.model, "offline", "brain must degrade to a live tier");
}

#[test]
fn heavy_tier_falls_back_through_brain_to_normal() {
    // With no OpenRouter key configured the heavy tier must walk down the
    // ladder instead of returning an empty backend.
    let creds = gemini_paid_and_deepseek();
    let target = resolve_tier_backend("heavy", &creds, 8_000, "refactor the whole repo");
    assert_dispatchable(&target, "heavy-fallback");
    assert_ne!(target.model, "offline", "heavy must not bottom out at offline");
}

#[test]
fn free_tier_resolves_without_paid_keys() {
    let creds = gemini_only();
    let target = resolve_tier_backend("free", &creds, 1_000, "quick question");
    assert_dispatchable(&target, "free");
    assert!(
        target.provider.contains("Free") || target.model.contains("flash"),
        "free tier should use a zero-cost engine, got '{}' / '{}'",
        target.provider,
        target.model
    );
}

#[test]
fn normal_tier_resolves_to_a_workhorse() {
    let creds = gemini_paid_and_deepseek();
    let target = resolve_tier_backend("normal", &creds, 12_000, "implement the endpoint");
    assert_dispatchable(&target, "normal");
}

#[test]
fn every_tier_is_total_without_credentials() {
    // The gateway must never panic on a missing key file; it degrades to
    // offline but stays dispatchable for all four tiers.
    let creds = empty_creds();
    for tier in ["free", "normal", "brain", "heavy"] {
        let target = resolve_tier_backend(tier, &creds, 1_000, "hello");
        assert_dispatchable(&target, tier);
    }
}

#[test]
fn unknown_tier_does_not_panic() {
    let creds = deepseek_only();
    let target = resolve_tier_backend("mystery-tier", &creds, 1_000, "hello");
    assert_dispatchable(&target, "unknown-tier");
}

// ---------------------------------------------------------------------------
// Explicit model requests (the "explicit" slice of the routing distribution).
// ---------------------------------------------------------------------------

#[test]
fn explicit_free_slug_honours_the_prefix() {
    let creds = gemini_only();
    // "laya/" prefix must be stripped before resolution.
    let target = resolve_explicit_model("laya/gemini-3.5-flash", &creds);
    if let Some(t) = target {
        assert_dispatchable(&t, "explicit/rdr-prefixed");
        assert!(
            !t.model.starts_with("laya/"),
            "prefix must be stripped, got '{}'",
            t.model
        );
    }
}

#[test]
fn explicit_unknown_model_returns_none_without_credentials() {
    // No keys: an unknown explicit model should report unresolvable rather
    // than fabricate a backend.
    let creds = empty_creds();
    assert!(
        resolve_explicit_model("totally-made-up-model", &creds).is_none(),
        "unknown model with no credentials must not resolve"
    );
}

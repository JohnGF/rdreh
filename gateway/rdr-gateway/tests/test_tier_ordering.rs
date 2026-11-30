//! Monotonic pairwise ranking tests for the System 1 tier classifier.
//!
//! These assert RELATIVE ordering only: a hard task must score a higher
//! `hard_margin` than an easy one. They are deliberately insensitive to
//! absolute threshold changes, so recalibrating `TierGate` (or retraining the
//! model within a sane range) does not break them -- only an inversion does.
//!
//! `#[ignore]` because they need the ~1.6 GB model assets + ONNX Runtime:
//!
//!     ORT_DYLIB_PATH=$PWD/lib/libonnxruntime.so \
//!         cargo test --test test_tier_ordering -- --ignored --nocapture
//!
//! Regenerate/extend the pairs after a deliberate model change.

use rdr_gateway::routing::neural::{load_embedded_model, score_embedded, TierGate, TierScore};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct OrderingFixture {
    version: String,
    pairs: Vec<Pair>,
    corpus: Vec<String>,
    tier_band: TierBand,
}

#[derive(Debug, Deserialize)]
struct Pair {
    harder: String,
    easier: String,
}

#[derive(Debug, Deserialize)]
struct TierBand {
    brain_min: usize,
    brain_max: usize,
    heavy_max: usize,
}

fn load_fixture() -> OrderingFixture {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tier_ordering.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("read tier_ordering.json"))
        .expect("parse tier_ordering.json")
}

fn model() -> std::sync::Arc<rdr_gateway::routing::neural::EmbeddedModel> {
    // One session per test process. Loading a full 421M model per test is
    // wasteful on CPU and exhausts VRAM when the provider is CUDA.
    static MODEL: std::sync::OnceLock<std::sync::Arc<rdr_gateway::routing::neural::EmbeddedModel>> =
        std::sync::OnceLock::new();
    MODEL
        .get_or_init(|| {
            load_embedded_model().expect(
                "embedded ONNX model unavailable -- set ORT_DYLIB_PATH and check model_assets/",
            )
        })
        .clone()
}

fn score(model: &rdr_gateway::routing::neural::EmbeddedModel, prompt: &str) -> TierScore {
    score_embedded(model, prompt).unwrap_or_else(|| panic!("scoring failed: {}", prompt))
}

#[test]
#[ignore = "needs ONNX model assets + ORT_DYLIB_PATH; run with --ignored"]
fn harder_tasks_score_above_easier_tasks() {
    let fixture = load_fixture();
    let m = model();
    let mut failures = Vec::new();

    for pair in &fixture.pairs {
        let hard = score(&m, &pair.harder);
        let easy = score(&m, &pair.easier);
        if hard.hard_margin() <= easy.hard_margin() {
            failures.push(format!(
                "inversion: '{:.40}' margin {:+.3} <= '{:.40}' margin {:+.3}",
                pair.harder,
                hard.hard_margin(),
                pair.easier,
                easy.hard_margin()
            ));
        }
    }

    println!("fixture v{}: {} pairs checked", fixture.version, fixture.pairs.len());
    assert!(
        failures.is_empty(),
        "{} of {} hard/easy pairs inverted:\n{}",
        failures.len(),
        fixture.pairs.len(),
        failures.join("\n")
    );
}

#[test]
#[ignore = "needs ONNX model assets + ORT_DYLIB_PATH; run with --ignored"]
fn tier_distribution_stays_inside_its_band() {
    // Calibration guard, not an accuracy claim: catches a gate that silently
    // collapses everything to one tier (the old failure mode) or over-escalates.
    let fixture = load_fixture();
    let m = model();
    let gate = TierGate::default();

    let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
    for prompt in &fixture.corpus {
        let tier = gate.decide(&score(&m, prompt));
        *counts.entry(tier).or_insert(0) += 1;
    }

    let brain = counts.get("brain").copied().unwrap_or(0);
    let heavy = counts.get("heavy").copied().unwrap_or(0);
    println!("corpus tier distribution: {:?}", counts);

    assert!(
        brain >= fixture.tier_band.brain_min,
        "brain tier starved: {} < {} -- the escalation gate may be unreachable again",
        brain,
        fixture.tier_band.brain_min
    );
    assert!(
        brain <= fixture.tier_band.brain_max,
        "brain tier flooded: {} > {} -- over-escalation on ordinary work",
        brain,
        fixture.tier_band.brain_max
    );
    assert!(
        heavy <= fixture.tier_band.heavy_max,
        "heavy tier flooded: {} > {}",
        heavy,
        fixture.tier_band.heavy_max
    );
}

#[test]
#[ignore = "needs ONNX model assets + ORT_DYLIB_PATH; run with --ignored"]
fn classifier_is_deterministic() {
    let fixture = load_fixture();
    let m = model();
    for prompt in fixture.corpus.iter().take(10) {
        let a = score(&m, prompt);
        let b = score(&m, prompt);
        assert_eq!(a, b, "non-deterministic scores for: {}", prompt);
    }
}

#[test]
#[ignore = "needs ONNX model assets + ORT_DYLIB_PATH; run with --ignored"]
fn classifier_never_emits_unroutable_tiers() {
    let fixture = load_fixture();
    let m = model();
    let gate = TierGate::default();
    for prompt in &fixture.corpus {
        let tier = gate.decide(&score(&m, prompt));
        assert!(
            matches!(tier, "free" | "normal" | "brain" | "heavy"),
            "unroutable tier '{}' for: {}",
            tier,
            prompt
        );
    }
}

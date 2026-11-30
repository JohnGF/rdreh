//! ONNX runtime fingerprint.
//!
//! Asserts that the embedded model produces the exact same probability vectors
//! it produced when the fixture was generated. This says NOTHING about whether
//! the routing decision is good -- it only proves the runtime, tensor layout and
//! weights are the ones we think they are, so that a failure elsewhere in the
//! routing tests can be attributed confidently.
//!
//! `#[ignore]` because it needs the model assets:
//!
//!     ORT_DYLIB_PATH=$PWD/lib/libonnxruntime.so \
//!         cargo test --test test_model_fingerprint -- --ignored
//!
//! On a legitimate model upgrade, regenerate `tests/fixtures/model_fingerprint.json`
//! via `rdr-classify --json` and record why in the commit message.

use rdr_gateway::routing::neural::{
    load_embedded_model_with, run_rubrics, score_embedded, state_ids, TierDevice,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Fingerprint {
    version: String,
    tolerance: f32,
    inputs: Vec<FingerprintInput>,
}

#[derive(Debug, Deserialize)]
struct FingerprintInput {
    prompt: String,
    p_qa: f32,
    p_lite: f32,
    p_med: f32,
    p_pro: f32,
}

#[test]
#[ignore = "needs ONNX model assets + ORT_DYLIB_PATH; run with --ignored"]
fn onnx_outputs_match_the_recorded_fingerprint() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/model_fingerprint.json");
    let fp: Fingerprint =
        serde_json::from_str(&std::fs::read_to_string(path).expect("read model_fingerprint.json"))
            .expect("parse model_fingerprint.json");

    // Pin the input configuration the fixture was recorded with: a 300-token
    // head and no tail. Production truncates to 128+32, which would change the
    // vectors without saying anything about the runtime or the weights.
    let model = load_embedded_model_with(6, 300, 0, TierDevice::Cpu).expect(
        "embedded ONNX model unavailable -- set ORT_DYLIB_PATH and check model_assets/",
    );

    println!("fingerprint v{} (tolerance {})", fp.version, fp.tolerance);

    for input in &fp.inputs {
        let s = score_embedded(&model, &input.prompt).expect("scoring failed");
        for (label, actual, expected) in [
            ("p_qa", s.p_qa, input.p_qa),
            ("p_lite", s.p_lite, input.p_lite),
            ("p_med", s.p_med, input.p_med),
            ("p_pro", s.p_pro, input.p_pro),
        ] {
            assert!(
                (actual - expected).abs() <= fp.tolerance,
                "{} drifted on '{}': recorded {:.6}, got {:.6} (delta {:.6} > {})",
                label,
                input.prompt,
                expected,
                actual,
                (actual - expected).abs(),
                fp.tolerance
            );
        }
    }
}

#[test]
#[ignore = "needs ONNX model assets + ORT_DYLIB_PATH; run with --ignored"]
fn batched_rubrics_match_one_at_a_time() {
    let model = load_embedded_model_with(6, 128, 32, TierDevice::Cpu).expect("embedded ONNX model unavailable");
    let [mode, diff] = model.rubrics();
    for prompt in [
        "what does this function do?",
        "Refactor the session tracker so expiry warnings fire once per window and add tests",
        &"fn main() { let x = 1; }\n".repeat(400),
    ] {
        let state = state_ids(&model, prompt).unwrap();
        let batched = run_rubrics(&model, &[mode, diff], &state).unwrap();
        let alone = [
            run_rubrics(&model, &[mode], &state).unwrap().remove(0),
            run_rubrics(&model, &[diff], &state).unwrap().remove(0),
        ];
        for (b, a) in batched.iter().zip(&alone) {
            assert_eq!(b.len(), a.len());
            for (x, y) in b.iter().zip(a) {
                assert!((x - y).abs() < 1e-4, "batched {b:?} vs alone {a:?} on {prompt:.40}");
            }
        }
    }
}

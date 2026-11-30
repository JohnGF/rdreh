//! Exact token-id parity against sequences produced by the Python tokenizer.
//!
//! The goldens are regenerated with:
//!   uv run --no-project --with tokenizers \
//!       crates/rdr-inference/tests/parity/gen_sequence_golden.py

use rdr_inference::Sequence;
use serde_json::Value;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("crate lives in crates/")
        .to_path_buf()
}

fn assets_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("model_assets")
}

fn golden() -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/parity/sequence_golden.json");
    let text = std::fs::read_to_string(&path).expect("golden file is committed");
    serde_json::from_str(&text).expect("golden JSON parses")
}

fn build(case: &Value) -> Sequence {
    let dir = std::env::var_os("LAYA_MODEL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(assets_dir);
    let cfg =
        rdr_inference::Config::load(&dir.join("rl_agent_config.json")).expect("config loads");
    let tok =
        tokenizers::Tokenizer::from_file(dir.join("tokenizer.json")).expect("tokenizer loads");
    let vocab = rdr_inference::Vocab::from_tokenizer(&tok).expect("special tokens present");
    let state_ids =
        rdr_inference::encode_state(&tok, &vocab, &case["state"]).expect("state encodes");
    let question =
        rdr_inference::normalize_question("q", &case["question"]).expect("question valid");
    rdr_inference::build_sequence(&tok, &vocab, &cfg, &question, &state_ids)
        .expect("sequence builds")
}

#[test]
fn sequences_match_the_python_tokenizer_exactly() {
    let cases = golden();
    assert!(cases.len() >= 3, "golden must cover choice, score and noul");
    let mut types = std::collections::BTreeSet::new();
    for case in &cases {
        types.insert(case["type"].as_str().expect("type").to_string());
        let expected_ids: Vec<i64> = case["ids"]
            .as_array()
            .expect("ids array")
            .iter()
            .map(|v| v.as_i64().expect("id"))
            .collect();
        let expected_markers: Vec<i64> = case["markers"]
            .as_array()
            .expect("markers array")
            .iter()
            .map(|v| v.as_i64().expect("marker"))
            .collect();

        let seq = build(case);
        assert_eq!(
            seq.ids, expected_ids,
            "{}/{}: token ids differ from the Python tokenizer",
            case["case"], case["qid"]
        );
        assert_eq!(
            seq.markers, expected_markers,
            "{}/{}: marker positions differ from the Python tokenizer",
            case["case"], case["qid"]
        );
    }
    assert!(types.contains("choice"));
    assert!(types.contains("score"));
    assert!(types.contains("noul"));
}

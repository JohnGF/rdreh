//! Rust port of Laya's decision model.
//!
//! Runs the exported ONNX encoder/head over the existing assets and reproduces the
//! Python service's answer shapes (`choice`, `score`, `noul`) without Python at
//! runtime.
//!
//! The reference implementation is the model card's `rl_common.py` /
//! `rl_agent_api.py` plus the gateway layer that adds labels and the act head.
//! `tests/parity/rl_reference.py` transcribes the sequence and decoding path so
//! the committed goldens can be regenerated without guessing.

pub mod config;
pub mod decode;
pub mod engine;
pub mod error;
pub mod sequence;

pub use config::Config;
pub use decode::{
    answer_confidence, confidence_from_probs, decode_answer, round4, softmax_with_temperature,
    temp_bucket,
};
pub use engine::{Device, Engine, MODEL_NAME, Prediction, model_dir};
pub use error::{Error, Result};
pub use sequence::{
    Question, Sequence, Vocab, build_sequence, encode_state, normalize_question, render_criterion,
    render_options, serialize_state,
};

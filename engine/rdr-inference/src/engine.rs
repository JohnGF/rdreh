//! ONNX-backed decision engine: asset discovery, batching and the response envelope.

use crate::config::{Config, TEMP_MIN};
use crate::decode::{decode_answer, softmax_with_temperature, temp_bucket};
use crate::error::{Error, Result};
use crate::sequence::{Vocab, build_sequence, encode_state, normalize_question, ordered_questions};
use ort::ep;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokenizers::Tokenizer;

pub const MODEL_NAME: &str = "rdr-rl-agent";

/// Execution provider selection for the decision model.
///
/// `Auto` tries CUDA and falls back to CPU when the GPU runtime is absent, so a
/// CPU-only install keeps working. `Cuda` never falls back: a missing provider
/// is an error, not a silent 14x slowdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Device {
    Auto,
    Cpu,
    Cuda,
}

impl Device {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "cpu" => Ok(Self::Cpu),
            "cuda" | "gpu" => Ok(Self::Cuda),
            other => Err(Error::Config {
                path: PathBuf::from("device"),
                message: format!("unknown device {other:?}; expected auto, cpu, or cuda"),
            }),
        }
    }
}

const CONFIG_FILE: &str = "rl_agent_config.json";
const MODEL_FILE: &str = "rdr_english.onnx";
const TOKENIZER_FILE: &str = "tokenizer.json";

/// Result of one `predict` call, shaped like the Python service's response body.
#[derive(Debug, Clone)]
pub struct Prediction {
    pub model: String,
    pub answers: Map<String, Value>,
    /// `usage.input_tokens`: sum of the per-question sequence lengths.
    pub input_tokens: usize,
}

impl Prediction {
    /// The full Python response envelope.
    pub fn to_json(&self) -> Value {
        json!({
            "model": self.model,
            "answers": Value::Object(self.answers.clone()),
            "usage": {"input_tokens": self.input_tokens, "output_tokens": 0},
        })
    }
}

/// Candidate directories in Python-service order: env, then the sibling gateway
/// assets (compile-time manifest path, no absolute checkout baked in), then `./model_assets`.
pub fn model_dir() -> Result<PathBuf> {
    let mut searched = Vec::new();
    if let Some(dir) = std::env::var_os("LAYA_MODEL_DIR") {
        let dir = PathBuf::from(dir);
        if assets_present(&dir) {
            return Ok(dir);
        }
        // An explicit override that does not resolve is a configuration error, not a
        // reason to silently use different weights.
        return Err(Error::AssetsNotFound {
            searched: vec![dir],
        });
    }

    let own_assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("model_assets");
    let gateway_assets = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("rdr-gateway")
        .join("model_assets");
    let cwd_relative = PathBuf::from("model_assets");
    for dir in [own_assets, gateway_assets, cwd_relative] {
        if assets_present(&dir) {
            return Ok(dir);
        }
        searched.push(dir);
    }
    Err(Error::AssetsNotFound { searched })
}

fn assets_present(dir: &Path) -> bool {
    dir.join(MODEL_FILE).is_file()
        && dir.join(TOKENIZER_FILE).is_file()
        && dir.join(CONFIG_FILE).is_file()
}

pub struct Engine {
    session: Mutex<Session>,
    device: Device,
    tokenizer: Tokenizer,
    vocab: Vocab,
    config: Config,
    model_dir: PathBuf,
}

/// Build a session with CUDA + CPU, or CPU only.
fn build_session(dir: &Path, cuda: bool) -> Result<Session> {
    let mut builder = Session::builder().map_err(|e| Error::Onnx(e.to_string()))?;
    builder = builder
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| Error::Onnx(e.to_string()))?;
    builder = if cuda {
        builder
            .with_execution_providers([ep::CUDA::default().build(), ep::CPU::default().build()])
            .map_err(|e| Error::Onnx(e.to_string()))?
    } else {
        builder
            .with_execution_providers([ep::CPU::default().build()])
            .map_err(|e| Error::Onnx(e.to_string()))?
            .with_intra_threads(6)
            .map_err(|e| Error::Onnx(e.to_string()))?
    };
    builder
        .commit_from_file(dir.join(MODEL_FILE))
        .map_err(|e| Error::Onnx(e.to_string()))
}

impl Engine {
    /// Load from an explicit asset directory, choosing the execution provider.
    pub fn load_from(dir: &Path) -> Result<Self> {
        Self::load_from_device(dir, Device::Auto)
    }

    /// Load from an explicit asset directory with an explicit device.
    pub fn load_from_device(dir: &Path, device: Device) -> Result<Self> {
        if !assets_present(dir) {
            return Err(Error::AssetsNotFound {
                searched: vec![dir.to_path_buf()],
            });
        }
        let config = Config::load(&dir.join(CONFIG_FILE))?;

        let tokenizer = Tokenizer::from_file(dir.join(TOKENIZER_FILE))
            .map_err(|e| Error::Tokenizer(e.to_string()))?;
        let vocab = Vocab::from_tokenizer(&tokenizer)?;

        let (session, effective) = match device {
            Device::Cpu => (build_session(dir, false)?, Device::Cpu),
            Device::Cuda => (build_session(dir, true)?, Device::Cuda),
            Device::Auto => match build_session(dir, true) {
                Ok(session) => (session, Device::Cuda),
                Err(err) => {
                    tracing::warn!(error = %err, "CUDA provider unavailable; using CPU");
                    (build_session(dir, false)?, Device::Cpu)
                }
            },
        };

        tracing::info!(
            dir = %dir.display(),
            device = ?effective,
            "loaded laya decision model"
        );
        Ok(Engine {
            session: Mutex::new(session),
            device: effective,
            tokenizer,
            vocab,
            config,
            model_dir: dir.to_path_buf(),
        })
    }

    /// Load through the standard asset search.
    pub fn load() -> Result<Self> {
        Self::load_with_device(Device::Auto)
    }

    /// Load through the standard asset search with an explicit device.
    pub fn load_with_device(device: Device) -> Result<Self> {
        let dir = model_dir()?;
        Self::load_from_device(&dir, device)
    }

    /// The provider actually in use.
    pub fn device(&self) -> Device {
        self.device
    }

    pub fn model_dir(&self) -> &Path {
        &self.model_dir
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn tokenizer(&self) -> &Tokenizer {
        &self.tokenizer
    }

    pub fn vocab(&self) -> &Vocab {
        &self.vocab
    }

    /// Run every question over one state in a single forward pass, matching
    /// `agent.py:predict_batch`'s single-state path.
    pub fn predict(&self, state: &Value, questions: &Map<String, Value>) -> Result<Prediction> {
        if questions.is_empty() {
            return Ok(Prediction {
                model: MODEL_NAME.to_string(),
                answers: Map::new(),
                input_tokens: 0,
            });
        }

        let ordered = ordered_questions(questions)?;
        let state_ids = encode_state(&self.tokenizer, &self.vocab, state)?;

        let mut sequences = Vec::with_capacity(ordered.len());
        for (qid, question) in &ordered {
            let seq = build_sequence(
                &self.tokenizer,
                &self.vocab,
                &self.config,
                question,
                &state_ids,
            )?;
            if seq.markers.is_empty() {
                return Err(Error::InvalidQuestion {
                    question: qid.clone(),
                    message: "no options survived truncation".to_string(),
                });
            }
            sequences.push(seq);
        }

        let input_tokens = sequences.iter().map(|s| s.ids.len()).sum();
        let batch = sequences.len();

        // Collate exactly like `common.py:collate_items`: pad ids with pad_id and
        // mask the padding, pad markers with 0 and mask them.
        let seq_len = sequences.iter().map(|s| s.ids.len()).max().unwrap_or(0);
        let options = sequences.iter().map(|s| s.markers.len()).max().unwrap_or(0);
        let mut input_ids = vec![self.vocab.pad; batch * seq_len];
        let mut attention_mask = vec![0i64; batch * seq_len];
        let mut marker_pos = vec![0i64; batch * options];
        let mut marker_mask = vec![false; batch * options];
        let mut qtype = vec![0i64; batch];

        for (row, (seq, (_, question))) in sequences.iter().zip(ordered.iter()).enumerate() {
            input_ids[row * seq_len..row * seq_len + seq.ids.len()].copy_from_slice(&seq.ids);
            attention_mask[row * seq_len..row * seq_len + seq.ids.len()].fill(1);
            for (j, &m) in seq.markers.iter().enumerate() {
                marker_pos[row * options + j] = m;
                marker_mask[row * options + j] = true;
            }
            qtype[row] = question.kind.index();
        }

        let (logits, logit_shape, act_logits, act_shape) = {
            let mut session = self
                .session
                .lock()
                .map_err(|_| Error::Inference("session mutex poisoned".into()))?;
            let outputs = session
                .run(ort::inputs![
                    Tensor::from_array((vec![batch, seq_len], input_ids))?,
                    Tensor::from_array((vec![batch, seq_len], attention_mask))?,
                    Tensor::from_array((vec![batch, options], marker_pos))?,
                    Tensor::from_array((vec![batch, options], marker_mask))?,
                    Tensor::from_array((vec![batch], qtype))?,
                ])
                .map_err(|e| Error::Onnx(e.to_string()))?;

            if outputs.len() < 2 {
                return Err(Error::Inference(format!(
                    "model returned {} outputs, expected logits and act_logits",
                    outputs.len()
                )));
            }
            let (logit_shape, logits) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| Error::Onnx(e.to_string()))?;
            let (act_shape, act_logits) = outputs[1]
                .try_extract_tensor::<f32>()
                .map_err(|e| Error::Onnx(e.to_string()))?;
            (
                logits.to_vec(),
                logit_shape.to_vec(),
                act_logits.to_vec(),
                act_shape.to_vec(),
            )
        };

        if logit_shape.len() != 2 || logit_shape[0] as usize != batch {
            return Err(Error::Inference(format!(
                "logits shape {logit_shape:?} does not match batch {batch}"
            )));
        }
        let stride = logit_shape[1] as usize;
        if stride < options {
            return Err(Error::Inference(format!(
                "logits stride {stride} is smaller than {options} options"
            )));
        }

        let act_rows = match act_shape.len() {
            2 => act_shape[0] as usize,
            1 => 1,
            other => {
                return Err(Error::Inference(format!(
                    "unexpected act_logits rank {other}: {act_shape:?}"
                )));
            }
        };
        if act_logits.len() < 2 {
            return Err(Error::Inference("act_logits is empty".into()));
        }

        let mut answers = Map::new();
        for (row, (qid, question)) in ordered.iter().enumerate() {
            let k = question.label_count();
            let row_logits = &logits[row * stride..row * stride + k];
            let scale = self.temperature_for(question.kind.index(), k);
            let p = softmax_with_temperature(row_logits, k, scale)?;
            let act_row = if act_rows > row { row } else { 0 };
            let act = softmax_with_temperature(&act_logits[act_row * 2..act_row * 2 + 2], 2, 1.0)?;
            answers.insert(qid.clone(), decode_answer(question, &p, k, act[0])?);
        }

        Ok(Prediction {
            model: MODEL_NAME.to_string(),
            answers,
            input_tokens,
        })
    }

    /// `temperature_by_options[bucket]`, falling back to the per-type temperature,
    /// exactly like `agent.py:_decode_answers`.
    fn temperature_for(&self, qtype: i64, k: usize) -> f64 {
        self.config
            .temperature_by_options
            .get(&temp_bucket(qtype, k))
            .copied()
            .unwrap_or(self.config.temperature[qtype as usize])
    }
}

/// Test helper: minimum temperature, re-exported for callers that inspect config.
pub const MIN_TEMPERATURE: f64 = TEMP_MIN;

/// Normalize and build one question's sequence. Exposed for parity tests.
pub fn sequence_for_question(
    engine: &Engine,
    state: &Value,
    qid: &str,
    qdef: &Value,
) -> Result<crate::sequence::Sequence> {
    let question = normalize_question(qid, qdef)?;
    let state_ids = encode_state(engine.tokenizer(), engine.vocab(), state)?;
    build_sequence(
        engine.tokenizer(),
        &engine.vocab,
        &engine.config,
        &question,
        &state_ids,
    )
}

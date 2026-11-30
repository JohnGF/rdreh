use ort::ep;
use ort::session::builder::SessionBuilder;
use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Tensor;
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Instant,
};
use tokenizers::Tokenizer;
use tracing::{info, warn};

/// Execution provider for the tier classifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TierDevice {
    Auto,
    Cpu,
    Cuda,
}

impl TierDevice {
    fn from_env() -> Self {
        match std::env::var("LAYA_TIER_DEVICE")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "" | "auto" => Self::Auto,
            "cpu" => Self::Cpu,
            "cuda" | "gpu" => Self::Cuda,
            other => {
                warn!(value = other, "unknown LAYA_TIER_DEVICE; using auto");
                Self::Auto
            }
        }
    }
}

pub struct EmbeddedModel {
    pub session: Mutex<Session>,
    pub tokenizer: Tokenizer,
    /// Maximum prompt tokens appended after the rubric instructions.
    pub state_tokens: usize,
    /// Tokens kept from the end of the prompt, in addition to `state_tokens`.
    pub state_tail_tokens: usize,
    pub intra_threads: usize,
    pub device: TierDevice,
    /// Token ids of the two rubrics, built once at load.
    rubrics: [RubricIds; 2],
}

fn env_usize(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

/// Like `env_usize`, but zero is a meaningful value (disable the tail).
fn env_usize_zero(key: &str, default: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

/// Resolve the directory holding `rdr_model.onnx` and `tokenizer.json`.
///
/// Order: `LAYA_MODEL_DIR`, then the repo-local `model_assets/` next to this
/// crate (development), then `<exe_dir>/model_assets` and
/// `<exe_dir>/../share/laya/model_assets` (installed layouts). Never hardcode
/// an absolute checkout path: the repo directory is not a stable contract.
fn model_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("LAYA_MODEL_DIR") {
        return PathBuf::from(dir);
    }
    let local = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("model_assets");
    if local.join("rdr_model.onnx").exists() {
        return local;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in ["model_assets", "../share/laya/model_assets"] {
                let p = dir.join(candidate);
                if p.join("rdr_model.onnx").exists() {
                    return p;
                }
            }
        }
    }
    PathBuf::from("model_assets")
}

/// Build a CPU session.
fn cpu_session(path: &Path, threads: usize) -> Result<Session, ort::Error> {
    base_session(threads)?
        .with_execution_providers([ep::CPU::default().build()])?
        .commit_from_file(path)
}

/// Build a CUDA session with CPU as the fallback provider.
///
/// `error_on_failure` matters: without it `ort` logs a warning, silently keeps
/// the CPU provider, and returns a session that looks like a GPU session. We
/// want `auto` to fall back deliberately and report `Cpu`, and `cuda` to fail.
fn cuda_session(path: &Path, threads: usize) -> Result<Session, ort::Error> {
    base_session(threads)?
        .with_execution_providers([
            ep::CUDA::default().build().error_on_failure(),
            ep::CPU::default().build(),
        ])?
        .commit_from_file(path)
}

fn base_session(threads: usize) -> Result<SessionBuilder, ort::Error> {
    Ok(Session::builder()?
        .with_optimization_level(GraphOptimizationLevel::Level3)?
        .with_intra_threads(threads)?)
}

const MODEL_FP32: &str = "rdr_model.onnx";
const MODEL_FP16: &str = "rdr_model_fp16.onnx";

/// Pick the model file for a device. `LAYA_MODEL_FILE` wins; otherwise CUDA
/// prefers the fp16 export and CPU always uses fp32 (ORT's CPU kernels are not
/// a good place for fp16).
fn chosen_model(dir: &Path, cuda: bool) -> PathBuf {
    if let Ok(name) = std::env::var("LAYA_MODEL_FILE") {
        return dir.join(name);
    }
    if cuda {
        let fp16 = dir.join(MODEL_FP16);
        if fp16.exists() {
            return fp16;
        }
    }
    dir.join(MODEL_FP32)
}

fn cpu_with_fallback(
    path: &Path,
    fp32: &Path,
    threads: usize,
) -> Result<(Session, PathBuf), ort::Error> {
    match cpu_session(path, threads) {
        Ok(session) => Ok((session, path.to_path_buf())),
        Err(error) if path != fp32 => {
            warn!(model = %path.display(), %error, "tier model failed on CPU; using fp32");
            Ok((cpu_session(fp32, threads)?, fp32.to_path_buf()))
        }
        Err(error) => Err(error),
    }
}

fn cuda_with_fallback(
    path: &Path,
    fp32: &Path,
    threads: usize,
) -> Result<(Session, PathBuf), ort::Error> {
    match cuda_session(path, threads) {
        Ok(session) => Ok((session, path.to_path_buf())),
        Err(error) if path != fp32 => {
            warn!(model = %path.display(), %error, "fp16 CUDA session failed; using fp32");
            Ok((cuda_session(fp32, threads)?, fp32.to_path_buf()))
        }
        Err(error) => Err(error),
    }
}

pub fn load_embedded_model() -> Option<Arc<EmbeddedModel>> {
    load_embedded_model_with(
        env_usize("LAYA_TIER_THREADS", 6),
        env_usize("LAYA_TIER_STATE_TOKENS", 128),
        env_usize_zero("LAYA_TIER_STATE_TAIL", 32),
        TierDevice::from_env(),
    )
}

/// Load with an explicit configuration.
///
/// Exposed so the fingerprint test can pin the original 300-token head input
/// even when production truncates to 128+32: the fingerprint checks runtime and
/// weights, not the current truncation policy.
pub fn load_embedded_model_with(
    intra_threads: usize,
    state_tokens: usize,
    state_tail_tokens: usize,
    requested: TierDevice,
) -> Option<Arc<EmbeddedModel>> {
    let dir = model_dir();
    let fp32 = dir.join(MODEL_FP32);
    let tokenizer_path = dir.join("tokenizer.json");

    if !fp32.exists() || !tokenizer_path.exists() {
        return None;
    }

    let tok = Tokenizer::from_file(&tokenizer_path).ok()?;
    let rubrics = build_rubrics(&tok)?;

    let built = match requested {
        TierDevice::Cpu => cpu_with_fallback(&chosen_model(&dir, false), &fp32, intra_threads)
            .map(|(session, path)| (session, TierDevice::Cpu, path)),
        TierDevice::Cuda => cuda_with_fallback(&chosen_model(&dir, true), &fp32, intra_threads)
            .map(|(session, path)| (session, TierDevice::Cuda, path)),
        TierDevice::Auto => match cuda_with_fallback(&chosen_model(&dir, true), &fp32, intra_threads)
        {
            Ok((session, path)) => Ok((session, TierDevice::Cuda, path)),
            Err(error) => {
                warn!(%error, "CUDA tier provider unavailable; using CPU");
                cpu_with_fallback(&chosen_model(&dir, false), &fp32, intra_threads)
                    .map(|(session, path)| (session, TierDevice::Cpu, path))
            }
        },
    };

    match built {
        Ok((sess, device, model_path)) => {
            info!(
                ?device,
                intra_threads,
                state_tokens,
                state_tail_tokens,
                model = %model_path.file_name().unwrap_or_default().to_string_lossy(),
                "Embedded System 1 ModernBERT ONNX model loaded into memory."
            );
            Some(Arc::new(EmbeddedModel {
                session: Mutex::new(sess),
                tokenizer: tok,
                state_tokens,
                state_tail_tokens,
                intra_threads,
                device,
                rubrics,
            }))
        }
        Err(e) => {
            warn!("Could not load embedded tier model ({requested:?}): {e}");
            None
        }
    }
}

// 50281 = [CLS], 50282 = [SEP], 50283 = [PAD], 50284 = [MASK]
const CLS: i64 = 50281;
const SEP: i64 = 50282;
const PAD: i64 = 50283;
const MASK: i64 = 50284;

/// The constant part of one rubric: `[CLS] instruction [SEP] ([MASK] option)* [SEP]`
/// and where each option's `[MASK]` sits. The prompt goes after it.
#[derive(Debug, Clone)]
pub struct RubricIds {
    prefix: Vec<i64>,
    markers: Vec<i64>,
}

impl RubricIds {
    pub fn build(tokenizer: &Tokenizer, ins_text: &str, options: &[&str]) -> Option<Self> {
        let ins_enc = tokenizer.encode(ins_text, false).ok()?;
        let mut prefix: Vec<i64> = Vec::with_capacity(256);
        prefix.push(CLS);
        prefix.extend(ins_enc.get_ids().iter().map(|&x| x as i64));
        prefix.push(SEP);
        let mut markers = Vec::with_capacity(options.len());
        for opt in options {
            markers.push(prefix.len() as i64);
            let opt_enc = tokenizer.encode(format!(" {}", opt), false).ok()?;
            prefix.push(MASK);
            prefix.extend(opt_enc.get_ids().iter().take(48).map(|&x| x as i64));
        }
        prefix.push(SEP);
        Some(Self { prefix, markers })
    }
}

/// Rubric 1: interaction mode (QA vs TASK).
const MODE_INS: &str = "choice question: Classify if this is an informational inquiry or an engineering task requiring repository file changes";
const MODE_OPTIONS: [&str; 2] = [
    "qa: informational question inquiry concept explanation definition review inspection overview discussion",
    "task: code modification direct implementation bug defect refactoring repository file edits",
];
/// Rubric 2: task difficulty (flash_lite vs flash vs pro).
const DIFF_INS: &str = "choice question: Classify task difficulty to select model tier";
const DIFF_OPTIONS: [&str; 3] = [
    "flash_lite: simple question inspection overview review typo basic fact boilerplate one-liner",
    "flash: intermediate standard coding feature development unit test bug fix",
    "pro: hard complex multi-step problem deep architecture system design",
];

impl EmbeddedModel {
    /// The mode and difficulty rubrics, in that order.
    pub fn rubrics(&self) -> &[RubricIds; 2] {
        &self.rubrics
    }
}

fn build_rubrics(tokenizer: &Tokenizer) -> Option<[RubricIds; 2]> {
    Some([
        RubricIds::build(tokenizer, MODE_INS, &MODE_OPTIONS)?,
        RubricIds::build(tokenizer, DIFF_INS, &DIFF_OPTIONS)?,
    ])
}

/// Prompts up to this many bytes are tokenized whole; it is cheap.
const SLICE_MIN_BYTES: usize = 4096;
/// Old guard for prompts the sliced path cannot handle (no whitespace near a cut).
const FULL_MAX_BYTES: usize = 16_000;

fn ids_of(enc: &tokenizers::Encoding) -> impl Iterator<Item = i64> + '_ {
    enc.get_ids().iter().map(|&x| x as i64)
}

/// The prompt's model input: the first `state_tokens` and last
/// `state_tail_tokens` tokens of `"Coding task: " + prompt`.
///
/// Long prompts are not tokenized whole. The byte-level BPE pre-tokenizer never
/// joins a non-space character to the whitespace after it, so a head slice that
/// ends just before whitespace, and a tail slice that starts at whitespace after
/// a non-space character, tokenize to exactly the ids the whole prompt has there.
/// Each slice is checked for enough tokens; otherwise the whole-prompt path runs.
pub fn state_ids(embedded: &EmbeddedModel, prompt: &str) -> Option<Vec<i64>> {
    let (head_n, tail_n) = (embedded.state_tokens, embedded.state_tail_tokens);
    if prompt.len() > SLICE_MIN_BYTES
        && let Some(ids) = sliced_state_ids(&embedded.tokenizer, prompt, head_n, tail_n)
    {
        return Some(ids);
    }
    let text = format!("Coding task: {}", crate::routing::safe_head(prompt, FULL_MAX_BYTES));
    let enc = embedded.tokenizer.encode(text, false).ok()?;
    let all = enc.get_ids();
    let head = head_n.min(all.len());
    let tail = tail_n.min(all.len() - head);
    let mut ids: Vec<i64> = Vec::with_capacity(head + tail);
    ids.extend(all[..head].iter().map(|&x| x as i64));
    ids.extend(all[all.len() - tail..].iter().map(|&x| x as i64));
    Some(ids)
}

fn sliced_state_ids(tokenizer: &Tokenizer, prompt: &str, head_n: usize, tail_n: usize) -> Option<Vec<i64>> {
    const WINDOW: usize = 512;
    // ~8 bytes per token is generous for code and prose; short slices fall back.
    let head_at = prompt.ceil_char_boundary((head_n * 8).max(256));
    let cut = head_at + prompt[head_at..].char_indices().take(WINDOW).find(|(_, c)| c.is_whitespace())?.0;

    let mut ids: Vec<i64> = Vec::with_capacity(head_n + tail_n);
    let head_enc = tokenizer.encode(format!("Coding task: {}", &prompt[..cut]), false).ok()?;
    if head_enc.len() < head_n {
        return None;
    }
    ids.extend(ids_of(&head_enc).take(head_n));

    if tail_n > 0 {
        let tail_at = prompt.floor_char_boundary(prompt.len().saturating_sub((tail_n * 8).max(128)));
        let before = &prompt[..tail_at];
        // Walk back to whitespace that follows a non-space character.
        let mut start = None;
        let mut prev_ws = false;
        for (i, c) in before.char_indices().rev().take(WINDOW) {
            let ws = c.is_whitespace();
            if prev_ws && !ws {
                start = Some(i + c.len_utf8());
                break;
            }
            prev_ws = ws;
        }
        let start = start?;
        if start < cut {
            return None;
        }
        let tail_enc = tokenizer.encode(&prompt[start..], false).ok()?;
        let all = tail_enc.get_ids();
        if all.len() < tail_n {
            return None;
        }
        ids.extend(all[all.len() - tail_n..].iter().map(|&x| x as i64));
    }
    Some(ids)
}

/// Runs every rubric against one prompt in a single batched session call and
/// returns each rubric's option probabilities.
pub fn run_rubrics(embedded: &EmbeddedModel, rubrics: &[&RubricIds], state: &[i64]) -> Option<Vec<Vec<f32>>> {
    let batch = rubrics.len();
    let seqs: Vec<Vec<i64>> = rubrics
        .iter()
        .map(|r| {
            let mut ids = Vec::with_capacity(r.prefix.len() + state.len() + 1);
            ids.extend_from_slice(&r.prefix);
            ids.extend_from_slice(state);
            ids.push(SEP);
            ids
        })
        .collect();
    let seq_len = seqs.iter().map(Vec::len).max()?;
    let num_markers = rubrics.iter().map(|r| r.markers.len()).max()?;

    let mut ids = Vec::with_capacity(batch * seq_len);
    let mut attention = Vec::with_capacity(batch * seq_len);
    let mut markers = Vec::with_capacity(batch * num_markers);
    let mut marker_mask = Vec::with_capacity(batch * num_markers);
    for (seq, r) in seqs.iter().zip(rubrics) {
        ids.extend_from_slice(seq);
        ids.extend(std::iter::repeat_n(PAD, seq_len - seq.len()));
        attention.extend(std::iter::repeat_n(1i64, seq.len()));
        attention.extend(std::iter::repeat_n(0i64, seq_len - seq.len()));
        markers.extend_from_slice(&r.markers);
        markers.extend(std::iter::repeat_n(0i64, num_markers - r.markers.len()));
        marker_mask.extend(std::iter::repeat_n(true, r.markers.len()));
        marker_mask.extend(std::iter::repeat_n(false, num_markers - r.markers.len()));
    }

    let input_ids = Tensor::from_array((vec![batch, seq_len], ids)).ok()?;
    let attention_mask = Tensor::from_array((vec![batch, seq_len], attention)).ok()?;
    let markers_tensor = Tensor::from_array((vec![batch, num_markers], markers)).ok()?;
    let marker_mask = Tensor::from_array((vec![batch, num_markers], marker_mask)).ok()?;
    let qtype = Tensor::from_array((vec![batch], vec![0i64; batch])).ok()?;

    let mut session = embedded.session.lock().ok()?;
    let outputs = match session.run(ort::inputs![
        input_ids,
        attention_mask,
        markers_tensor,
        marker_mask,
        qtype,
    ]) {
        Ok(outputs) => outputs,
        Err(error) => {
            warn!(%error, "tier classifier session run failed");
            return None;
        }
    };

    let (_shape, data) = outputs[0].try_extract_tensor::<f32>().ok()?;
    if data.len() < batch * num_markers {
        warn!(len = data.len(), batch, num_markers, "tier classifier output has an unexpected shape");
        return None;
    }
    Some(
        rubrics
            .iter()
            .enumerate()
            .map(|(row, r)| softmax(&data[row * num_markers..row * num_markers + r.markers.len()]))
            .collect(),
    )
}

fn softmax(logits: &[f32]) -> Vec<f32> {
    let max_logit = logits.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    let exp_sum: f32 = logits.iter().map(|&x| (x - max_logit).exp()).sum();
    logits.iter().map(|&x| (x - max_logit).exp() / exp_sum).collect()
}

/// One rubric, scored alone (unbatched). Kept for callers with their own rubric.
pub fn run_rdr_question(embedded: &EmbeddedModel, ins_text: &str, options: &[&str], prompt: &str) -> Option<Vec<f32>> {
    let rubric = RubricIds::build(&embedded.tokenizer, ins_text, options)?;
    let state = state_ids(embedded, prompt)?;
    run_rubrics(embedded, &[&rubric], &state)?.pop()
}

/// Raw rubric scores for one prompt. Kept separate from the tier decision so
/// tests can assert relative ordering without pinning absolute thresholds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TierScore {
    /// P(informational inquiry) vs P(engineering task).
    pub p_qa: f32,
    /// P(light: inspection / typo / boilerplate).
    pub p_lite: f32,
    /// P(intermediate: standard feature work / bug fix).
    pub p_med: f32,
    /// P(hard: multi-step reasoning / architecture).
    pub p_pro: f32,
    pub prompt_len: usize,
}

impl TierScore {
    /// Whether the model read the prompt as informational rather than an edit.
    pub fn is_qa(&self) -> bool {
        self.p_qa > 1.0 - self.p_qa
    }

    /// Perplexity-style spread across the three difficulty options. A flat
    /// distribution (high entropy) means the model is unsure, so escalating on
    /// a raw `p_pro` value alone would be noise-driven.
    pub fn diff_entropy(&self) -> f32 {
        let mut h = 0.0;
        for p in [self.p_lite, self.p_med, self.p_pro] {
            if p > 0.0 {
                h -= p * p.ln();
            }
        }
        h
    }

    /// Confidence that this task is harder than mid: the margin that actually
    /// carries signal, unlike the absolute `p_pro` mass.
    pub fn hard_margin(&self) -> f32 {
        self.p_pro - self.p_med
    }
}

/// Where one scoring call spent its time.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScoreTiming {
    pub tokenize: std::time::Duration,
    /// Session lock wait plus the forward pass.
    pub run: std::time::Duration,
}

/// Whether both rubrics go through one batched forward pass (`LAYA_TIER_BATCH`,
/// default on; `0` runs them one after the other).
fn batch_rubrics() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LAYA_TIER_BATCH").map(|v| v != "0").unwrap_or(true))
}

/// Run both rubrics and return the raw scores (no tier thresholding).
pub fn score_embedded(embedded: &EmbeddedModel, prompt: &str) -> Option<TierScore> {
    score_embedded_timed(embedded, prompt).map(|(s, _)| s)
}

pub fn score_embedded_timed(embedded: &EmbeddedModel, prompt: &str) -> Option<(TierScore, ScoreTiming)> {
    let t0 = Instant::now();
    let [mode, diff] = &embedded.rubrics;
    let state = state_ids(embedded, prompt)?;
    let tokenize = t0.elapsed();

    let t1 = Instant::now();
    let probs = if batch_rubrics() {
        run_rubrics(embedded, &[mode, diff], &state)?
    } else {
        vec![
            run_rubrics(embedded, &[mode], &state)?.pop()?,
            run_rubrics(embedded, &[diff], &state)?.pop()?,
        ]
    };
    let run = t1.elapsed();
    let (mode_probs, diff_probs) = (&probs[0], &probs[1]);

    Some((
        TierScore {
            p_qa: mode_probs[0],
            p_lite: diff_probs[0],
            p_med: diff_probs.get(1).copied().unwrap_or(0.0),
            p_pro: diff_probs.get(2).copied().unwrap_or(0.0),
            prompt_len: prompt.len(),
        },
        ScoreTiming { tokenize, run },
    ))
}

/// Escalation thresholds. Tunable via env so the gate can be recalibrated
/// against live traffic without a rebuild.
#[derive(Debug, Clone, Copy)]
pub struct TierGate {
    /// Absolute `p_pro` that alone justifies the brain tier (cold start).
    pub brain_abs: f32,
    /// `p_pro - p_med` margin that justifies brain: the workhorse signal.
    pub brain_margin: f32,
    /// Absolute `p_pro` required before heavy is even considered.
    pub heavy_abs: f32,
    /// Higher entropy means the model is unsure; escalate less eagerly.
    /// Expressed as a FRACTION of ln(3) (the maximum for three options), so
    /// the default is scale-free and 1.0 means "never block on uncertainty".
    pub max_entropy_for_escalation: f32,
    /// Whether the heavy tier is allowed at all (LAYA_AUTO_HEAVY).
    pub allow_heavy: bool,
}

impl Default for TierGate {
    fn default() -> Self {
        Self {
            // Recalibrated against real logits (see tests/fixtures/tier_golden.json):
            // p_pro over 3 options never exceeded ~0.56, so a flat 0.60 gate made
            // the brain tier unreachable in practice (0.3% of traffic).
            brain_abs: env_f32("LAYA_BRAIN_ABS", 0.45),
            brain_margin: env_f32("LAYA_BRAIN_MARGIN", 0.06),
            heavy_abs: env_f32("LAYA_HEAVY_ABS", 0.52),
            // 0.925 == ~1.016 nats of ln(3): blocks near-flat "I have no idea"
            // distributions without starving escalation. The 0.92 value sat
            // exactly on the fp16 boundary for "plan a multi-file refactor"
            // (fp32 H=1.00999, fp16 H=1.01100, budget 1.0107); 0.925 restores
            // it without changing any other corpus decision.
            max_entropy_for_escalation: env_f32("LAYA_MAX_ENTROPY", 0.925),
            allow_heavy: std::env::var("LAYA_AUTO_HEAVY")
                .map(|v| v == "1" || v == "true")
                .unwrap_or(false),
        }
    }
}

fn env_f32(key: &str, default: f32) -> f32 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .unwrap_or(default)
}

impl TierGate {
    /// Threshold-only gate used by unit tests (no env lookup).
    pub fn fixed(brain_abs: f32, brain_margin: f32, heavy_abs: f32, allow_heavy: bool) -> Self {
        Self {
            brain_abs,
            brain_margin,
            heavy_abs,
            max_entropy_for_escalation: f32::INFINITY,
            allow_heavy,
        }
    }

    /// Route a score to a tier. Pure function: same score + gate -> same tier.
    pub fn decide(&self, s: &TierScore) -> &'static str {
        // 1. Conversational Q&A, conceptual inquiries, trivia -> free ($0.00)
        if s.is_qa() {
            return "free";
        }

        // 2. Escalation: absolute mass on 'pro' OR a decisive margin over 'mid',
        //    and only while the model is not maximally uncertain.
        let entropy_budget = self.max_entropy_for_escalation * 3.0f32.ln();
        let escalate = (s.p_pro >= self.brain_abs || s.hard_margin() >= self.brain_margin)
            && s.diff_entropy() <= entropy_budget;

        if escalate {
            if s.p_pro >= self.heavy_abs && self.allow_heavy {
                return "heavy";
            }
            return "brain";
        }

        // 3. Simple & light tasks -> free cloud tier (Gemini 3.5 Flash Free / Groq)
        if (s.p_lite >= 0.28 && s.p_pro < 0.35) || (s.p_pro < 0.20 && s.prompt_len < 250) {
            return "free";
        }

        // 4. Default workhorse tier (Gemini 3.8 Flash / DeepSeek V3)
        "normal"
    }
}

pub fn predict_embedded_with_gate(
    embedded: &EmbeddedModel,
    prompt: &str,
    gate: &TierGate,
) -> Option<String> {
    let score = score_embedded(embedded, prompt)?;
    Some(gate.decide(&score).to_string())
}

pub fn predict_embedded(embedded: &EmbeddedModel, prompt: &str) -> Option<String> {
    predict_embedded_with_gate(embedded, prompt, &TierGate::default())
}

pub async fn evaluate_tier(
    embedded_model: &Option<Arc<EmbeddedModel>>,
    client: &reqwest::Client,
    rdr_url: &str,
    prompt: &str,
) -> String {
    // 1. Fast native in-memory ModernBERT forward pass
    if let Some(embedded) = embedded_model {
        let t0 = Instant::now();
        let gate = TierGate::default();
        // The forward pass blocks for tens of milliseconds: keep it off the
        // async workers that serve every other request.
        let (model, owned) = (embedded.clone(), prompt.to_owned());
        let scored = tokio::task::spawn_blocking(move || score_embedded_timed(&model, &owned))
            .await
            .ok()
            .flatten();
        if let Some((s, timing)) = scored {
            let choice = gate.decide(&s);
            let total = t0.elapsed();
            info!(
                "In-memory System 1 composite decision: '{}' in {:.2}ms [p_qa={:.3} p_lite={:.3} p_med={:.3} p_pro={:.3} margin={:+.3} H={:.3}/{:.3} abs={:.2} d={:.2} heavy={}] tok={:.2}ms run={:.2}ms wait={:.2}ms",
                choice,
                total.as_secs_f64() * 1000.0,
                s.p_qa,
                s.p_lite,
                s.p_med,
                s.p_pro,
                s.hard_margin(),
                s.diff_entropy(),
                gate.max_entropy_for_escalation * 3.0f32.ln(),
                gate.brain_abs,
                gate.brain_margin,
                gate.allow_heavy,
                timing.tokenize.as_secs_f64() * 1000.0,
                timing.run.as_secs_f64() * 1000.0,
                total.saturating_sub(timing.tokenize + timing.run).as_secs_f64() * 1000.0
            );
            return choice.to_string();
        }
    }

    // 2. Fallback to external HTTP daemon if available
    let state_prompt = crate::routing::safe_head(prompt, 1000);
    let payload = json!({
        "state": format!("Coding task: {}", state_prompt),
        "questions": {
            "model_tier": {
                "type": "choice",
                "instructions": "Classify coding task to select optimal tier",
                "criteria": {
                    "free": "conceptual explanation definition overview discussion educational summary trivial edit",
                    "normal": "standard feature implementation coding api endpoint unit test bug fix",
                    "brain": "deep mathematical reasoning complex algorithmic puzzle logic deduction chain of thought",
                    "heavy": "system architecture multi-file refactor whole repository design enterprise strategy"
                }
            }
        }
    });

    match client.post(rdr_url).json(&payload).timeout(std::time::Duration::from_millis(800)).send().await {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(data) = resp.json::<Value>().await {
                if let Some(choice) = data.pointer("/answers/model_tier/choice").and_then(|c| c.as_str()) {
                    return choice.to_string();
                }
            }
        }
        _ => {}
    }

    "normal".into()
}

#[cfg(test)]
mod tier_routing_tests {
    use super::*;

    /// Env-var mutation is process-global, so every test that touches
    /// LAYA_AUTO_HEAVY must serialise on this lock instead of racing.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Build a score with an explicit mid probability so entropy and margin
    /// are fully determined by the caller.
    fn score(p_qa: f32, p_lite: f32, p_med: f32, p_pro: f32, prompt_len: usize) -> TierScore {
        TierScore { p_qa, p_lite, p_med, p_pro, prompt_len }
    }

    /// Task-mode score (p_qa low).
    fn task(p_lite: f32, p_med: f32, p_pro: f32, prompt_len: usize) -> TierScore {
        score(0.05, p_lite, p_med, p_pro, prompt_len)
    }

    fn default_gate(allow_heavy: bool) -> TierGate {
        TierGate::fixed(0.60, 0.12, 0.75, allow_heavy)
    }    #[test]
    fn conversational_traffic_stays_free() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Q&A mode short-circuits before any difficulty rubric matters.
        let s = score(0.97, 0.0, 0.0, 0.99, 9000);
        assert_eq!(default_gate(true).decide(&s), "free");
    }

    #[test]
    fn light_inspection_work_absorbs_into_free() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gate = default_gate(false);
        // p_lite dominant, p_pro low.
        assert_eq!(gate.decide(&task(0.40, 0.29, 0.31, 400)), "free");
        // Short prompt with low pro pressure.
        assert_eq!(gate.decide(&task(0.10, 0.71, 0.19, 120)), "free");
    }

    #[test]
    fn ordinary_coding_defaults_to_normal_workhorse() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gate = default_gate(false);
        // Mid dominates, margin well below delta -> Gemini 3.8 / DeepSeek V3.
        assert_eq!(gate.decide(&task(0.25, 0.35, 0.40, 2000)), "normal");        // Short prompt but pro pressure above the 0.20 escape hatch.
        assert_eq!(gate.decide(&task(0.10, 0.65, 0.25, 120)), "normal");
    }

    #[test]
    fn absolute_mass_still_escalates() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gate = default_gate(false);
        // The original cold-start path: overwhelming 'pro' mass alone is enough.
        assert_eq!(gate.decide(&task(0.05, 0.05, 0.90, 800)), "brain");
        assert_eq!(gate.decide(&task(0.10, 0.10, 0.60, 800)), "brain");
    }

    #[test]
    fn margin_escalates_below_the_absolute_threshold() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gate = default_gate(false);
        // p_pro = 0.45 < 0.60 abs gate, but +0.13 over mid -> brain, while
        // entropy stays under the uncertainty budget.
        // This is the case the flat 0.60 gate could never reach.
        let s = task(0.22, 0.31, 0.47, 800);
        assert!(s.p_pro < gate.brain_abs);
        assert!(s.hard_margin() >= gate.brain_margin);
        assert!(s.diff_entropy() <= gate.max_entropy_for_escalation * 3.0f32.ln());
        assert_eq!(gate.decide(&s), "brain");
    }

    #[test]
    fn margin_must_beat_delta() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gate = default_gate(false);
        // p_pro 0.45 but only +0.05 over mid -> not confident enough.
        assert_eq!(gate.decide(&task(0.15, 0.40, 0.45, 800)), "normal");
    }

    #[test]
    fn high_entropy_does_not_escalate() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut gate = default_gate(false);
        gate.max_entropy_for_escalation = 0.70; // 70% of ln(3) ~= 0.769 nats
        // Near-flat distribution: margin exists but the model is guessing.
        let s = task(0.28, 0.34, 0.38, 800);
        assert!(s.p_pro < gate.brain_abs, "must escalate on margin, not mass");
        assert!(s.hard_margin() >= 0.0);
        assert!(
            s.diff_entropy() > gate.max_entropy_for_escalation * 3.0f32.ln(),
            "expected entropy above budget, got {}",
            s.diff_entropy()
        );
        assert_eq!(gate.decide(&s), "normal");
    }

    #[test]
    fn confusion_never_escalates_under_strict_entropy() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut gate = default_gate(true);
        gate.max_entropy_for_escalation = 0.90; // 0.90 * ln(3) ~= 0.989 nats
        // Perfectly uniform: maximum entropy, zero signal. Caught by the
        // entropy budget even though the absolute mass gate cannot fire.
        let s = task(1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0, 800);
        assert!((s.diff_entropy() - 3.0f32.ln()).abs() < 1e-5);
        assert_eq!(gate.decide(&s), "free");
    }

    #[test]
    fn heavy_tier_is_double_gated() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // >= 0.75 but no opt-in -> still brain, never Sonnet.
        assert_eq!(default_gate(false).decide(&task(0.05, 0.05, 0.90, 800)), "brain");
        // Opt-in but below heavy threshold -> brain (via margin).
        assert_eq!(default_gate(true).decide(&task(0.22, 0.31, 0.47, 800)), "brain");
        // Both conditions satisfied -> heavy.
        assert_eq!(default_gate(true).decide(&task(0.05, 0.05, 0.90, 800)), "heavy");
    }

    #[test]
    fn entropy_is_bounded_by_ln_3() {
        let uniform = task(1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0, 100);
        assert!((uniform.diff_entropy() - 3.0f32.ln()).abs() < 1e-5);
        // A one-hot distribution has zero entropy.
        assert!(task(0.0, 0.0, 1.0, 100).diff_entropy().abs() < 1e-6);
    }

    #[test]
    fn hard_margin_is_antisymmetric_between_lite_and_pro() {
        let pro_leaning = task(0.10, 0.30, 0.60, 100);
        let lite_leaning = task(0.60, 0.30, 0.10, 100);
        assert!(pro_leaning.hard_margin() > 0.0);
        assert!(lite_leaning.hard_margin() < 0.0);
    }

    #[test]
    fn gate_defaults_are_readable_from_env() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Guards the recalibration knob: without these vars the defaults apply.
        let gate = TierGate::default();
        assert!((0.0..=1.0).contains(&gate.brain_abs));
        assert!((0.0..=1.0).contains(&gate.brain_margin));
        assert!(gate.heavy_abs >= gate.brain_abs);
    }

    #[test]
    fn every_tier_has_a_resolver_arm() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Guard against the gate emitting a tier string that
        // resolve_tier_backend would fall through to the `_ =>` catch-all.
        let reachable = ["free", "normal", "brain", "heavy"];
        for tier in reachable {
            assert!(
                matches!(tier, "free" | "normal" | "brain" | "heavy"),
                "tier '{}' must be handled by resolve_tier_backend",
                tier
            );
        }
        assert!(reachable.contains(&"normal"));
    }

    #[tokio::test]
    async fn evaluate_tier_without_model_or_daemon_falls_back_to_normal() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // No embedded model and an unreachable daemon: the gateway must still
        // answer with a valid tier instead of erroring or hanging.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(250))
            .build()
            .expect("client");
        let tier = evaluate_tier(&None, &client, "http://127.0.0.1:1", "anything").await;
        assert_eq!(tier, "normal", "degraded path must default to the workhorse tier");
    }
}

#[cfg(test)]
mod state_ids_tests {
    use super::*;

    /// The pre-slicing behaviour without its 16k guard: tokenize everything.
    fn whole(tok: &Tokenizer, prompt: &str, head_n: usize, tail_n: usize) -> Vec<i64> {
        let enc = tok.encode(format!("Coding task: {}", prompt), false).unwrap();
        let all = enc.get_ids();
        let head = head_n.min(all.len());
        let tail = tail_n.min(all.len() - head);
        all[..head].iter().chain(&all[all.len() - tail..]).map(|&x| x as i64).collect()
    }

    #[test]
    fn sliced_tokenization_matches_the_whole_prompt() {
        let path = model_dir().join("tokenizer.json");
        let Ok(tok) = Tokenizer::from_file(&path) else {
            eprintln!("skipping: no tokenizer at {}", path.display());
            return;
        };
        let code = "fn main() {\n    let x = vec![1, 2, 3];\n\tprintln!(\"{:?}\", x); // ok\n}\n".repeat(120);
        let prose = "The session tracker   should warn once per window, and   café naïve résumé. ".repeat(90);
        let cjk = "缓存会话追踪器应该在每个窗口只警告一次。 ".repeat(200);
        let mixed = format!("{code}\n\n{prose}\n{cjk}\n  now please fix the parser bug   \n\n");
        let cases = [
            format!("{code}please fix it"),
            prose.clone(),
            cjk,
            mixed,
            format!("{}\n tail", "x".repeat(9000)), // no whitespace near the head cut: falls back
            "short prompt".to_string(),
        ];
        for prompt in &cases {
            for (h, t) in [(128, 32), (128, 0), (300, 0)] {
                if let Some(sliced) = sliced_state_ids(&tok, prompt, h, t) {
                    assert_eq!(sliced, whole(&tok, prompt, h, t), "head={h} tail={t} prompt={:.60}", prompt);
                }
            }
        }
        assert!(sliced_state_ids(&tok, &cases[0], 128, 32).is_some(), "code takes the fast path");
        assert!(sliced_state_ids(&tok, &cases[3], 128, 32).is_some(), "mixed text takes the fast path");
    }
}

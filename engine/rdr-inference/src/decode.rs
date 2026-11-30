//! Temperature scaling, confidence formulas and typed answer construction,
//! ported from `agent.py:_decode_answers` and `common.py`.

use crate::error::{Error, Result};
use crate::sequence::{Criteria, Question};
use serde_json::{Map, Value, json};

/// `common.py:temp_bucket`.
pub fn temp_bucket(qtype: i64, k: usize) -> String {
    let name = match qtype {
        0 => "choice",
        1 => "score",
        2 => "noul",
        other => return format!("unknown:{other}"),
    };
    let size = if k <= 2 {
        "2"
    } else if k <= 5 {
        "3-5"
    } else if k <= 10 {
        "6-10"
    } else {
        "11+"
    };
    format!("{name}:{size}")
}

/// `exp(z - max(z)) / sum(...)` over the first `k` logits, in the same f32
/// arithmetic the Python path uses.
pub fn softmax_with_temperature(logits: &[f32], k: usize, temperature: f64) -> Result<Vec<f32>> {
    if k == 0 {
        return Err(Error::Inference("question has no options".into()));
    }
    if logits.len() < k {
        return Err(Error::Inference(format!(
            "model returned {} logits for {k} options",
            logits.len()
        )));
    }
    let t = temperature as f32;
    let scaled: Vec<f32> = logits[..k].iter().map(|v| v / t).collect();
    let max = scaled.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let exps: Vec<f32> = scaled.iter().map(|v| (v - max).exp()).collect();
    let sum: f32 = exps.iter().sum();
    if !sum.is_finite() || sum <= 0.0 {
        return Err(Error::Inference("softmax denominator is not finite".into()));
    }
    Ok(exps.into_iter().map(|v| v / sum).collect())
}

/// `common.py:answer_confidence`: max probability mass.
pub fn answer_confidence(p: &[f32], k: usize) -> f64 {
    if k < 1 {
        return 1.0;
    }
    p[..k]
        .iter()
        .copied()
        .fold(f32::NEG_INFINITY, f32::max)
        .clamp(0.0, 1.0) as f64
}

/// `common.py:confidence_from_probs`: 1 - H(p)/ln(k), clipped to [0, 1].
pub fn confidence_from_probs(p: &[f32], k: usize) -> f64 {
    if k < 2 {
        return 1.0;
    }
    // Python computes the entropy in float32 (`np.log` on an f32 array) and only
    // widens for the division by `math.log(k)`.
    let mut entropy = 0.0f32;
    for &v in &p[..k] {
        let q = v.clamp(1e-12, 1.0);
        entropy += -q * q.ln();
    }
    (1.0 - entropy as f64 / (k as f64).ln()).clamp(0.0, 1.0)
}

/// Python's `round(x, 4)`: correctly rounded decimal with ties to even, applied
/// to the f32-derived value. Formatting the exact binary value (rather than
/// multiplying by 1e4, which loses precision) is what `round` does internally.
pub fn round4(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.4}").parse::<f64>().unwrap_or(x)
}

/// First index of the maximum, matching `np.argmax` (lowest index on ties).
fn argmax(p: &[f32]) -> usize {
    let mut best = 0usize;
    let mut best_value = f32::NEG_INFINITY;
    for (i, &v) in p.iter().enumerate() {
        if v > best_value {
            best_value = v;
            best = i;
        }
    }
    best
}

fn number(x: f64) -> Value {
    // Rounding can produce -0.0; Python prints "-0.0" too, so keep the sign.
    json!(round4(x))
}

/// `agent.py:_decode_answers` for one question. `question` supplies labels and
/// raw criteria; `p` is the temperature-scaled distribution over `k` options.
pub fn decode_answer(
    question: &Question,
    p: &[f32],
    k: usize,
    act_probability: f32,
) -> Result<Value> {
    if p.len() < k || k == 0 {
        return Err(Error::Inference(
            "probability vector shorter than option count".into(),
        ));
    }
    let ans_conf = number(answer_confidence(p, k));
    let action = json!({ "act_probability": number(act_probability as f64) });

    match &question.criteria {
        Criteria::Choice(items) => {
            if items.len() != k {
                return Err(Error::Inference(format!(
                    "choice has {} labels but {k} model options",
                    items.len()
                )));
            }
            let mut probabilities = Map::new();
            for ((label, _), value) in items.iter().zip(p.iter()) {
                probabilities.insert(label.clone(), number(*value as f64));
            }
            let choice = items[argmax(&p[..k])].0.clone();
            let mut answer = Map::new();
            answer.insert("type".into(), json!("choice"));
            answer.insert("choice".into(), json!(choice));
            answer.insert("probabilities".into(), Value::Object(probabilities));
            answer.insert("confidence".into(), number(confidence_from_probs(p, k)));
            answer.insert("answer_confidence".into(), ans_conf);
            answer.insert("action".into(), action);
            Ok(Value::Object(answer))
        }
        Criteria::Score(items) => {
            if items.len() != k {
                return Err(Error::Inference(format!(
                    "score has {} levels but {k} model options",
                    items.len()
                )));
            }
            let expected: f64 = p[..k]
                .iter()
                .enumerate()
                .map(|(i, &v)| i as f64 * v as f64)
                .sum();
            let mut legend = Map::new();
            let mut probabilities = Map::new();
            for (i, value) in items.iter().enumerate() {
                legend.insert(i.to_string(), value.clone());
                probabilities.insert(i.to_string(), number(p[i] as f64));
            }
            let mut answer = Map::new();
            answer.insert("type".into(), json!("score"));
            answer.insert("score".into(), number(expected));
            answer.insert("legend".into(), Value::Object(legend));
            answer.insert("probabilities".into(), Value::Object(probabilities));
            answer.insert("confidence".into(), number(confidence_from_probs(p, k)));
            answer.insert("answer_confidence".into(), ans_conf);
            answer.insert("action".into(), action);
            Ok(Value::Object(answer))
        }
        Criteria::Noul { .. } => {
            if k < 2 {
                return Err(Error::Inference("noul question needs two options".into()));
            }
            let p1 = p[1] as f64;
            let mut answer = Map::new();
            answer.insert("type".into(), json!("noul"));
            answer.insert("noul".into(), number(p1));
            answer.insert("confidence".into(), number(p1.max(1.0 - p1)));
            answer.insert("answer_confidence".into(), ans_conf);
            answer.insert("action".into(), action);
            Ok(Value::Object(answer))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_match_python_sizes() {
        assert_eq!(temp_bucket(0, 2), "choice:2");
        assert_eq!(temp_bucket(0, 3), "choice:3-5");
        assert_eq!(temp_bucket(1, 5), "score:3-5");
        assert_eq!(temp_bucket(2, 2), "noul:2");
        assert_eq!(temp_bucket(0, 10), "choice:6-10");
        assert_eq!(temp_bucket(0, 11), "choice:11+");
        assert_eq!(temp_bucket(0, 0), "choice:2");
    }

    #[test]
    fn softmax_matches_reference_on_hand_values() {
        let p = softmax_with_temperature(&[1.0, 0.0], 2, 1.0).unwrap();
        let e = 1.0f32 / (1.0 + (-1.0f32).exp());
        assert!((p[0] - e).abs() < 1e-6);
        assert!((p[0] + p[1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn higher_temperature_flattens() {
        let sharp = softmax_with_temperature(&[4.0, 0.0], 2, 0.5).unwrap();
        let flat = softmax_with_temperature(&[4.0, 0.0], 2, 5.0).unwrap();
        assert!(sharp[0] > flat[0]);
    }

    #[test]
    fn confidence_matches_definition() {
        let p = [0.5f32, 0.5];
        assert!((confidence_from_probs(&p, 2) - 0.0).abs() < 1e-9);
        assert!((answer_confidence(&p, 2) - 0.5).abs() < 1e-9);

        let p = [1.0f32, 0.0];
        assert!((confidence_from_probs(&p, 2) - 1.0).abs() < 1e-9);
        assert!((answer_confidence(&p, 2) - 1.0).abs() < 1e-9);

        // k < 2 is defined as fully confident.
        assert_eq!(confidence_from_probs(&[1.0], 1), 1.0);
    }

    #[test]
    fn confidence_is_clipped() {
        let p = [0.999_999_9f32, 0.000_000_1];
        let c = confidence_from_probs(&p, 2);
        assert!((0.0..=1.0).contains(&c));
    }

    #[test]
    fn rounding_matches_python_round() {
        // Values and expected results cross-checked against Python's `round(x, 4)`.
        assert_eq!(round4(0.12345), 0.1235);
        assert_eq!(round4(0.00025), 0.0003);
        assert_eq!(round4(0.00035), 0.0003);
        assert_eq!(round4(1.00005), 1.0001);
        assert_eq!(round4(0.57024), 0.5702);
        assert_eq!(round4(0.000025), 0.0);
        assert_eq!(round4(-0.000025), -0.0);
        assert_eq!(round4(f64::INFINITY), f64::INFINITY);
    }

    #[test]
    fn argmax_breaks_ties_to_the_first_label() {
        assert_eq!(argmax(&[0.4, 0.4, 0.2]), 0);
        assert_eq!(argmax(&[0.2, 0.5, 0.5]), 1);
    }
}

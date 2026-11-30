//! Prompt-cache usage normalisation.
//!
//! Providers report prompt-cache effectiveness in three incompatible dialects:
//!
//! * OpenAI / OpenRouter: `usage.prompt_tokens_details.cached_tokens`
//! * DeepSeek direct:     `usage.prompt_cache_hit_tokens` / `prompt_cache_miss_tokens`
//! * Anthropic:           `usage.cache_read_input_tokens` / `cache_creation_input_tokens`
//!
//! This module flattens all three into [`CachedUsage`] so the gateway can answer
//! "is prompt caching actually working?" without caring which provider replied.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Normalised prompt-cache accounting for a single request.
///
/// `prompt_tokens` is *derived* for providers that only report a hit/miss split.
/// `cached_tokens` and `cache_write_tokens` are deliberately kept separate: a
/// cache write is not a cache hit and must never inflate the hit ratio.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedUsage {
    /// Total prompt tokens billed for this request.
    pub prompt_tokens: u64,
    /// Prompt tokens served from the provider's prompt cache.
    pub cached_tokens: u64,
    /// Tokens written into the provider cache (Anthropic `cache_creation_input_tokens`).
    /// Excluded from `cached_tokens` and from the hit ratio numerator.
    pub cache_write_tokens: u64,
    /// Completion tokens, when reported.
    pub completion_tokens: u64,
}

impl CachedUsage {
    /// Fraction of prompt tokens served from cache, clamped into `0.0..=1.0`.
    ///
    /// Returns `None` when the denominator is unusable (`prompt_tokens == 0`) or
    /// when the provider reported no cache field at all, so that a missing
    /// measurement is never silently read as "caching is broken".
    pub fn hit_ratio(&self) -> Option<f64> {
        if self.prompt_tokens == 0 {
            return None;
        }
        Some((self.cached_tokens as f64 / self.prompt_tokens as f64).clamp(0.0, 1.0))
    }
}

/// Extract normalised cache usage from any provider's `usage` object.
///
/// Returns `None` when the `usage` key is absent or is not an object. Returns
/// `Some` with zeroed counters when `usage` exists but carries no cache fields,
/// which keeps "provider reported nothing" distinguishable from "no usage block".
pub fn parse_usage(usage: Option<&Value>) -> Option<CachedUsage> {
    let u = usage?.as_object()?;

    let num = |k: &str| u.get(k).and_then(|v| v.as_u64());

    let completion_tokens = num("completion_tokens")
        .or_else(|| num("output_tokens"))
        .unwrap_or(0);

    // --- OpenAI / OpenRouter ---------------------------------------------
    let openai_cached = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64());

    // --- DeepSeek direct --------------------------------------------------
    let ds_hit = num("prompt_cache_hit_tokens");
    let ds_miss = num("prompt_cache_miss_tokens");

    // --- Anthropic --------------------------------------------------------
    let an_read = num("cache_read_input_tokens");
    let an_write = num("cache_creation_input_tokens");

    let has_any_cache_field =
        openai_cached.is_some() || ds_hit.is_some() || an_read.is_some() || an_write.is_some();

    if !has_any_cache_field {
        // `usage` present but no cache accounting: return zeros, not None.
        return Some(CachedUsage {
            prompt_tokens: num("prompt_tokens")
                .or_else(|| num("input_tokens"))
                .unwrap_or(0),
            cached_tokens: 0,
            cache_write_tokens: 0,
            completion_tokens,
        });
    }

    let cached_tokens = openai_cached.or(ds_hit).or(an_read).unwrap_or(0);
    let cache_write_tokens = an_write.unwrap_or(0);

    // Prefer an explicitly reported prompt total; otherwise reconstruct it.
    // DeepSeek: hit + miss. Anthropic: read + write + uncached remainder.
    //
    // NOTE: Anthropic's `input_tokens` *excludes* cache-read/write tokens, so it
    // must not be taken at face value when cache counters are present — it has to
    // be summed with them to get the billed prompt total.
    let prompt_tokens = num("prompt_tokens")
        .or_else(|| match (ds_hit, ds_miss) {
            (Some(h), Some(m)) => Some(h + m),
            _ => None,
        })
        .or_else(|| {
            num("input_tokens").map(|i| i + cached_tokens + cache_write_tokens)
        })
        .unwrap_or(cached_tokens + cache_write_tokens);

    Some(CachedUsage {
        prompt_tokens,
        cached_tokens,
        cache_write_tokens,
        completion_tokens,
    })
}

/// Merge two partial usage readings for the same request.
///
/// SSE backends routinely split `usage` across chunks (`input_tokens` in one,
/// `output_tokens` in another). Plain overwrite would discard the first chunk;
/// this keeps the maximum of every counter.
pub fn merge_usage(prev: Option<CachedUsage>, next: CachedUsage) -> CachedUsage {
    match prev {
        None => next,
        Some(p) => CachedUsage {
            prompt_tokens: p.prompt_tokens.max(next.prompt_tokens),
            cached_tokens: p.cached_tokens.max(next.cached_tokens),
            cache_write_tokens: p.cache_write_tokens.max(next.cache_write_tokens),
            completion_tokens: p.completion_tokens.max(next.completion_tokens),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // T1
    #[test]
    fn openai_cached_tokens_detail() {
        let u = json!({
            "prompt_tokens": 2048,
            "completion_tokens": 50,
            "total_tokens": 2098,
            "prompt_tokens_details": { "cached_tokens": 1792 }
        });
        let r = parse_usage(Some(&u)).unwrap();
        assert_eq!(r.prompt_tokens, 2048);
        assert_eq!(r.cached_tokens, 1792);
        // ratio must use prompt_tokens, never total_tokens
        let ratio = r.hit_ratio().unwrap();
        assert!((ratio - 1792.0 / 2048.0).abs() < 1e-9);
    }

    // T2
    #[test]
    fn anthropic_read_and_write_stay_separate() {
        let u = json!({
            "input_tokens": 20,
            "output_tokens": 5,
            "cache_read_input_tokens": 900,
            "cache_creation_input_tokens": 100
        });
        let r = parse_usage(Some(&u)).unwrap();
        assert_eq!(r.cached_tokens, 900);
        assert_eq!(r.cache_write_tokens, 100);
        // writes must never inflate hits
        assert_ne!(r.cached_tokens, 1000);
        // billed prompt total = uncached + read + write
        assert_eq!(r.prompt_tokens, 1020);
    }

    // T3
    #[test]
    fn deepseek_hit_miss_split() {
        let u = json!({
            "prompt_cache_hit_tokens": 640,
            "prompt_cache_miss_tokens": 60,
            "completion_tokens": 10
        });
        let r = parse_usage(Some(&u)).unwrap();
        assert_eq!(r.prompt_tokens, 700);
        assert_eq!(r.cached_tokens, 640);
    }

    // T4
    #[test]
    fn absent_usage_is_none_not_zero() {
        assert_eq!(parse_usage(None), None);
        assert_eq!(parse_usage(Some(&json!(null))), None);
        assert_eq!(parse_usage(Some(&json!("oops"))), None);

        // usage present but no cache fields -> Some with zeros, ratio None-ish
        let r = parse_usage(Some(&json!({"prompt_tokens": 100}))).unwrap();
        assert_eq!(r.cached_tokens, 0);
        assert_eq!(r.hit_ratio(), Some(0.0));
    }

    // T5
    #[test]
    fn zero_prompt_tokens_does_not_divide_by_zero() {
        let u = json!({
            "prompt_tokens": 0,
            "prompt_tokens_details": { "cached_tokens": 10 }
        });
        let r = parse_usage(Some(&u)).unwrap();
        assert_eq!(r.hit_ratio(), None);
        assert_eq!(r.cached_tokens, 10, "raw numbers preserved");
    }

    // T6
    #[test]
    fn cached_exceeding_prompt_is_clamped() {
        let u = json!({
            "prompt_tokens": 100,
            "prompt_tokens_details": { "cached_tokens": 500 }
        });
        let r = parse_usage(Some(&u)).unwrap();
        assert_eq!(r.hit_ratio(), Some(1.0));
    }

    // T8
    #[test]
    fn merge_keeps_both_partial_chunks() {
        let a = json!({ "input_tokens": 300, "output_tokens": 0 });
        let b = json!({ "input_tokens": 0, "output_tokens": 42 });
        let m = merge_usage(parse_usage(Some(&a)), parse_usage(Some(&b)).unwrap());
        assert_eq!(m.prompt_tokens, 300);
        assert_eq!(m.completion_tokens, 42);
    }

    #[test]
    fn merge_from_none() {
        let n = CachedUsage { prompt_tokens: 7, ..Default::default() };
        assert_eq!(merge_usage(None, n.clone()), n);
    }
}

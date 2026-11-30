//! Script and language detection for a routing state: script counts, mixed-script segments,
//! Latin diacritic heuristics and stopword-based language guesses.
//!
//! Mirrors `laya/lang.py`. Detection only describes the state; checkpoint selection lives in
//! [`super::policy`].

use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

/// Diacritic rate above which Latin text is treated as non-English (`lang.NON_EN_DIACRITIC_RATE`).
pub const NON_EN_DIACRITIC_RATE: f64 = 0.02;
/// Diacritic rate above which English function words can no longer rescue the text
/// (`lang.ENGLISH_RESCUE_DIACRITIC_RATE`).
pub const ENGLISH_RESCUE_DIACRITIC_RATE: f64 = 0.06;
/// Share of non-Latin letters that marks a Latin-dominant state as non-Latin
/// (`lang.NON_LATIN_FRACTION`).
pub const NON_LATIN_FRACTION: f64 = 0.2;
/// Lower share of non-Latin letters that marks a state as non-Latin when it also carries
/// [`NON_LATIN_MIN_LETTERS`] non-Latin letters (`lang.NON_LATIN_MIN_FRACTION`).
pub const NON_LATIN_MIN_FRACTION: f64 = 0.1;
/// Minimum non-Latin letter count for [`NON_LATIN_MIN_FRACTION`].
pub const NON_LATIN_MIN_LETTERS: usize = 10;

/// Characters of a state that language detection reads (`lang.state_text` default).
const MAX_STATE_TEXT_CHARS: usize = 4000;
/// Maximum nesting depth walked when collecting string leaves (`lang._iter_text`).
const MAX_DEPTH: usize = 6;
/// Evidence behind a script/language decision, mirroring `lang.analyse`'s result dict.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Detection {
    /// Dominant script: `latin`, `unknown`, a named script, or `other`.
    pub script: String,
    /// Named non-English language, when one had enough evidence.
    pub language: Option<String>,
    /// Whether the English checkpoint is expected to read this state.
    pub is_english: bool,
    /// No language was identified (not the same answer as "English").
    pub language_undecided: bool,
    /// Fraction of characters carrying a non-English diacritic, rounded to 4 places.
    pub diacritic_rate: f64,
    /// Fraction of alphabetic characters outside the Latin script, rounded to 4 places.
    pub non_latin_fraction: f64,
    /// A line or field that read as non-English inside otherwise-English state.
    pub mixed_segment: Option<String>,
    /// Per-script fractions, Latin first. Not part of the wire format.
    #[serde(skip)]
    pub script_profile: Vec<(String, f64)>,
}

/// Analyse the state's script and language, mirroring `lang.analyse`.
pub fn analyse(state: &Value) -> Detection {
    let mut result = analyse_text(&state_text(state, MAX_STATE_TEXT_CHARS));

    if !(result.script == "latin" && result.is_english) {
        return result;
    }

    let mut leaves: Vec<&str> = Vec::new();
    iter_text(state, 0, &mut leaves);

    if leaves.len() > 1 || leaves.iter().any(|leaf| leaf.contains('\n')) {
        if let Some((language, mixed)) = non_english_segment(state, MAX_STATE_TEXT_CHARS) {
            result.language = Some(language.to_string());
            result.is_english = false;
            result.language_undecided = false;
            result.mixed_segment = Some(mixed);
        }
    }

    // A scalar state was read whole above; there is no other part to be outvoted by.
    let scalar = matches!(state, Value::String(_) | Value::Null);
    if scalar || !result.is_english {
        return result;
    }

    let mut best_n: isize = -1;
    let mut best: Option<Detection> = None;
    for leaf in leaves {
        if let Some(det) = leaf_non_english(leaf) {
            let n_alpha = alpha_count(take_chars(leaf, MAX_STATE_TEXT_CHARS)) as isize;
            if n_alpha > best_n {
                best_n = n_alpha;
                best = Some(det);
            }
        }
    }

    if let Some(best) = best {
        result.language = best.language;
        result.is_english = false;
        result.language_undecided = best.language_undecided;
    }
    result
}

/// True when the English checkpoint can be expected to read this state.
pub fn is_english(state: &Value) -> bool {
    analyse(state).is_english
}
// --------------------------------------------------------------------------- lang.analyse internals

fn analyse_text(text: &str) -> Detection {
    let counts = script_counts(text);
    let profile = profile_from_counts(&counts);
    let mut script = script_from_counts(&counts).to_string();
    let non_latin = if profile.is_empty() {
        0.0
    } else {
        round4(1.0 - profile_value(&profile, "latin"))
    };
    let n_non_latin = py_round(non_latin * alpha_count(text) as f64);

    if script == "latin"
        && !non_latin_words(text).is_empty()
        && (non_latin >= NON_LATIN_FRACTION
            || (non_latin >= NON_LATIN_MIN_FRACTION && n_non_latin >= NON_LATIN_MIN_LETTERS as f64))
    {
        script = first_max_non_latin_script(&profile).to_string();
    }

    if script == "unknown" {
        return Detection {
            script,
            language: None,
            is_english: true,
            language_undecided: true,
            diacritic_rate: 0.0,
            non_latin_fraction: 0.0,
            mixed_segment: None,
            script_profile: profile,
        };
    }

    if script != "latin" {
        return Detection {
            script,
            language: None,
            is_english: false,
            language_undecided: true,
            diacritic_rate: 0.0,
            non_latin_fraction: non_latin,
            mixed_segment: None,
            script_profile: profile,
        };
    }

    let latin = latin_profile(text);
    let language = latin.language;
    let undecided = language.is_none();
    let english = language == Some("en") || (undecided && !latin.looks_non_english);
    Detection {
        script: "latin".to_string(),
        language: language.map(str::to_string),
        is_english: english,
        language_undecided: undecided,
        diacritic_rate: round4(latin.diacritic_rate),
        non_latin_fraction: non_latin,
        mixed_segment: None,
        script_profile: profile,
    }
}

struct LatinProfile {
    language: Option<&'static str>,
    diacritic_rate: f64,
    looks_non_english: bool,
}

fn latin_profile(text: &str) -> LatinProfile {
    // `github.com`, `user@acme.com` and `v1.2.3` are identifiers, not prose: their pieces
    // collide with function words (`com`, `o`, `e`).
    let without_identifiers = identifier_re().replace_all(text, " ");
    // 'İ'.lower() is 'i' + a combining dot, which matches no word list.
    let normalised = without_identifiers.replace('İ', "i").to_lowercase();
    let words = find_words(&normalised);

    let lowered = text.to_lowercase();
    let diac = lowered
        .chars()
        .filter(|ch| NON_EN_DIACRITICS.binary_search(ch).is_ok())
        .count();
    let diac_rate = diac as f64 / lowered.chars().count().max(1) as f64;
    let non_english = diac_rate >= NON_EN_DIACRITIC_RATE;

    if words.len() < 4 {
        return LatinProfile {
            language: None,
            diacritic_rate: diac_rate,
            looks_non_english: non_english,
        };
    }

    let scores: Vec<(&'static str, usize)> = STOP_WORDS
        .iter()
        .map(|(language, list)| {
            (
                *language,
                words
                    .iter()
                    .filter(|word| in_sorted(list, word))
                    .count(),
            )
        })
        .collect();
    let en = scores
        .iter()
        .find(|(language, _)| *language == "en")
        .map(|(_, score)| *score)
        .unwrap_or(0);

    let unique: BTreeSet<&str> = words.iter().copied().collect();

    // Only a language that matched at least one word no other list claims may be named:
    // shared function words alone (`la`, `e`, `o`) identify no particular language.
    let mut evidenced: Vec<(&'static str, usize)> = Vec::new();
    for (language, score) in &scores {
        if *language == "en" {
            continue;
        }
        let list = stop_words(language).unwrap_or(&[]);
        let has_unshared = unique
            .iter()
            .any(|word| in_sorted(list, word) && !in_sorted(SHARED_WORDS, word));
        if has_unshared {
            evidenced.push((language, *score));
        }
    }

    // Python's `max` keeps the first maximum, and `_STOP`'s order is the tie-break.
    let mut best_lg: Option<&'static str> = None;
    let mut best = 0usize;
    for (language, score) in &evidenced {
        if best_lg.is_none() || *score > best {
            best_lg = Some(language);
            best = *score;
        }
    }

    let mut language = None;
    if let Some(candidate) = best_lg {
        if best >= std::cmp::max(2, en + 2) {
            // a non-English language needs a clear margin over English function words
            language = Some(candidate);
        } else if non_english && best >= std::cmp::max(2, en) {
            // Needs two hits here too. One shared function word ("para" in Turkish text) named
            // Spanish on the strength of the diacritics alone.
            language = Some(candidate);
        } else if en > 0 && (!non_english || english_rescued_by_words(&unique, diac_rate)) {
            language = Some("en");
        }
    } else if en > 0 && (!non_english || english_rescued_by_words(&unique, diac_rate)) {
        language = Some("en");
    }

    LatinProfile {
        language,
        diacritic_rate: diac_rate,
        looks_non_english: non_english,
    }
}

fn english_rescued_by_words(words: &BTreeSet<&str>, diac_rate: f64) -> bool {
    if diac_rate >= ENGLISH_RESCUE_DIACRITIC_RATE {
        return false;
    }
    if words
        .iter()
        .filter(|word| in_sorted(EN_ONLY_WORDS, word))
        .count()
        < 2
    {
        return false;
    }
    words
        .iter()
        .filter(|word| {
            word.chars()
                .any(|ch| NON_EN_DIACRITICS.binary_search(&ch).is_ok())
        })
        .count()
        <= 1
}

fn named_prose_language(segment: &str) -> Option<&'static str> {
    if segment.trim().is_empty() || is_code_line(segment) {
        return None;
    }

    let prose = segment
        .split_whitespace()
        .filter(|token| !has_joined_identifier(token))
        .collect::<Vec<_>>()
        .join(" ");

    let prose = if prose.chars().any(|ch| ch.is_lowercase()) {
        // An all-caps token inside mixed-case text is an acronym or a code (`MON`, `LA`,
        // `COM`), not prose.
        drop_acronym_runs(&prose)
    } else {
        prose
    };

    let tokens = find_words(&prose);
    if tokens.len() < 4 {
        return None;
    }

    let language = latin_profile(&prose).language?;
    if language == "en" {
        return None;
    }

    let mut hits: BTreeSet<String> = BTreeSet::new();
    for token in &tokens {
        let lowered = token.to_lowercase();
        if in_sorted(stop_words(language).unwrap_or(&[]), &lowered) {
            hits.insert(lowered);
        }
    }
    if hits.len() < 2 {
        return None;
    }
    Some(language)
}

fn non_english_segment(state: &Value, max_chars: usize) -> Option<(&'static str, String)> {
    let mut leaves: Vec<&str> = Vec::new();
    iter_text(state, 0, &mut leaves);

    let mut seen = 0usize;
    for leaf in leaves {
        for segment in leaf.split('\n') {
            if seen >= max_chars {
                return None;
            }
            let segment = take_chars(segment, max_chars - seen);
            seen += segment.chars().count();
            if let Some(language) = named_prose_language(segment) {
                return Some((language, segment.trim().to_string()));
            }
        }
    }
    None
}

fn leaf_non_english(leaf: &str) -> Option<Detection> {
    let mut best_n: isize = -1;
    let mut best: Option<Detection> = None;

    for line in leaf.split('\n') {
        let sample = take_chars(line, MAX_STATE_TEXT_CHARS);
        if sample.trim().is_empty() || is_code_line(sample) {
            continue;
        }
        let det = analyse_text(sample);
        if det.is_english {
            continue;
        }
        match det.language.as_deref() {
            Some(language) if language != "en" => {
                if named_prose_language(sample).is_none() {
                    continue;
                }
            }
            _ => {
                if det.script != "latin" && det.script != "unknown" {
                    if !(!non_latin_words(sample).is_empty()
                        && alpha_count(sample) >= NON_LATIN_MIN_LETTERS)
                    {
                        continue;
                    }
                } else if !(det.language_undecided
                    && det.diacritic_rate >= NON_EN_DIACRITIC_RATE
                    && find_words(sample).len() >= 4)
                {
                    continue;
                }
            }
        }
        let n_alpha = alpha_count(sample) as isize;
        if n_alpha > best_n {
            best_n = n_alpha;
            best = Some(det);
        }
    }
    best
}

fn non_latin_words(text: &str) -> Vec<String> {
    let mut runs: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut script: Option<&'static str> = None;

    for ch in text.chars() {
        if is_combining(ch) {
            continue;
        }
        let found = script_of(ch);
        if found.is_some() && found == script {
            current.push(ch);
            continue;
        }
        if !current.is_empty() {
            runs.push(std::mem::take(&mut current));
        }
        match found {
            Some(name) => {
                current.push(ch);
                script = Some(name);
            }
            None => script = None,
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }

    runs.into_iter()
        .filter(|run| {
            let mut chars = run.chars();
            match (chars.next(), chars.count()) {
                (Some(first), rest) => rest >= 1 && !first.is_uppercase(),
                _ => false,
            }
        })
        .collect()
}

fn script_of(ch: char) -> Option<&'static str> {
    let cp = ch as u32;
    if cp < 0x0250
        || (0x1E00..=0x1EFF).contains(&cp)
        || (0xFF21..=0xFF3A).contains(&cp)
        || (0xFF41..=0xFF5A).contains(&cp)
    {
        return None;
    }
    for (name, ranges) in SCRIPT_RANGES {
        if ranges.iter().any(|&(lo, hi)| lo <= cp && cp <= hi) {
            return Some(name);
        }
    }
    None
}

fn script_counts(text: &str) -> Vec<(&'static str, usize)> {
    let mut counts: Vec<(&'static str, usize)> = Vec::new();
    let mut latin = 0usize;

    for ch in text.chars() {
        if !py_isalpha(ch) {
            continue;
        }
        let cp = ch as u32;
        if cp < 0x02B0
            || (0x1E00..=0x1EFF).contains(&cp)
            || (0xFF21..=0xFF3A).contains(&cp)
            || (0xFF41..=0xFF5A).contains(&cp)
        {
            latin += 1; // Latin, IPA Extensions, Ext-Additional, fullwidth
            continue;
        }
        let mut claimed = false;
        for (name, ranges) in SCRIPT_RANGES {
            if ranges.iter().any(|&(lo, hi)| lo <= cp && cp <= hi) {
                bump(&mut counts, name);
                claimed = true;
                break;
            }
        }
        if !claimed {
            // Alphabetic characters no range claims stay visible as non-Latin: an unreadable
            // script must not be handed to the English checkpoint.
            bump(&mut counts, "other");
        }
    }
    counts.push(("latin", latin));
    counts
}

fn bump(counts: &mut Vec<(&'static str, usize)>, name: &'static str) {
    if let Some(entry) = counts.iter_mut().find(|(key, _)| *key == name) {
        entry.1 += 1;
    } else {
        counts.push((name, 1));
    }
}

fn script_from_counts(counts: &[(&'static str, usize)]) -> &'static str {
    if counts.iter().all(|(_, value)| *value == 0) {
        return "unknown";
    }
    let mut best = counts[0];
    for entry in counts.iter().skip(1) {
        if entry.1 > best.1 {
            best = *entry;
        }
    }
    best.0
}

fn profile_from_counts(counts: &[(&'static str, usize)]) -> Vec<(String, f64)> {
    let total: usize = counts.iter().map(|(_, value)| *value).sum();
    if total == 0 {
        return Vec::new();
    }
    let mut ordered: Vec<(String, f64)> = Vec::new();
    // Keep Latin first in the public profile, as `lang._profile_from_counts` does.
    if let Some((_, latin)) = counts.iter().find(|(name, _)| *name == "latin") {
        if *latin > 0 {
            ordered.push(("latin".to_string(), *latin as f64 / total as f64));
        }
    }
    for (name, value) in counts {
        if *name != "latin" && *value > 0 {
            ordered.push((name.to_string(), *value as f64 / total as f64));
        }
    }
    ordered
}

fn profile_value(profile: &[(String, f64)], script: &str) -> f64 {
    profile
        .iter()
        .find(|(name, _)| name.as_str() == script)
        .map(|(_, value)| *value)
        .unwrap_or(0.0)
}

fn first_max_non_latin_script(profile: &[(String, f64)]) -> &str {
    let mut best: Option<(&str, f64)> = None;
    for (name, value) in profile {
        if name.as_str() == "latin" {
            continue;
        }
        match best {
            None => best = Some((name, *value)),
            Some((_, best_value)) if *value > best_value => best = Some((name, *value)),
            _ => {}
        }
    }
    // `non_latin_words` is only non-empty when a named or "other" script was counted, so a
    // profile with no non-Latin entry cannot reach here.
    best.map(|(name, _)| name).unwrap_or("unknown")
}

// --------------------------------------------------------------------------- text helpers

fn iter_text<'a>(state: &'a Value, depth: usize, out: &mut Vec<&'a str>) {
    if depth > MAX_DEPTH {
        return;
    }
    match state {
        Value::String(text) => out.push(text),
        Value::Object(map) => {
            for value in map.values() {
                iter_text(value, depth + 1, out);
            }
        }
        Value::Array(items) => {
            for value in items {
                iter_text(value, depth + 1, out);
            }
        }
        // Keys are ignored: they are usually English field names.
        _ => {}
    }
}

fn state_text(state: &Value, max_chars: usize) -> String {
    let mut leaves: Vec<&str> = Vec::new();
    iter_text(state, 0, &mut leaves);

    let mut parts: Vec<&str> = Vec::new();
    let mut budget: isize = max_chars as isize;
    for leaf in leaves {
        if budget <= 0 {
            break;
        }
        let count = leaf.chars().count() as isize;
        if count > budget {
            parts.push(take_chars(leaf, budget as usize));
            break;
        }
        parts.push(leaf);
        budget -= count + 1;
    }
    let joined = parts.join(" ");
    take_chars(&joined, max_chars).to_string()
}

/// Truncate to `max_chars` scalars, mirroring the Python slicing in `lang.state_text`.
///
/// Shared with [`crate::policy`] so its reason strings quote exactly the text the
/// detector analysed.
pub(crate) fn take_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// Count Python-`isalpha` scalars.
///
/// Shared with [`crate::policy`], which sizes a `lang_guess` against the same leaf
/// segment the detector scored.
pub(crate) fn alpha_count(text: &str) -> usize {
    text.chars().filter(|ch| py_isalpha(*ch)).count()
}

fn find_words(text: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start: Option<usize> = None;
    for (index, ch) in text.char_indices() {
        if is_py_word_char(ch) {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(begin) = start.take() {
            words.push(&text[begin..index]);
        }
    }
    if let Some(begin) = start {
        words.push(&text[begin..]);
    }
    words
}

/// Python's `[^\W\d_]`: a letter or numeric character that is not a decimal digit.
fn is_py_word_char(ch: char) -> bool {
    (py_isalpha(ch) || ch.is_numeric()) && ch.to_digit(10).is_none()
}

/// Python's `[^\W_]`: any alphanumeric character.
fn is_py_alnum(ch: char) -> bool {
    py_isalpha(ch) || ch.is_numeric()
}

/// Python's `str.isalpha`: general category L*, which excludes combining marks and `Nl`.
///
/// Rust's `char::is_alphabetic` is the Unicode `Alphabetic` property, which additionally covers
/// marks and letter numbers; `lang.py` uses `isalpha`, so the extras are subtracted here.
fn py_isalpha(ch: char) -> bool {
    if !ch.is_alphabetic() {
        return false;
    }
    let cp = ch as u32;
    !EXTRA_ALPHABETIC_RANGES
        .iter()
        .any(|&(lo, hi)| lo <= cp && cp <= hi)
}

fn in_sorted(list: &[&str], word: &str) -> bool {
    list.binary_search(&word).is_ok()
}

fn stop_words(language: &str) -> Option<&'static [&'static str]> {
    STOP_WORDS
        .iter()
        .find(|(name, _)| *name == language)
        .map(|(_, words)| *words)
}

fn py_isupper(text: &str) -> bool {
    let mut cased = false;
    for ch in text.chars() {
        if ch.is_lowercase() {
            return false;
        }
        if ch.is_uppercase() {
            cased = true;
        }
    }
    cased
}

fn py_round(value: f64) -> f64 {
    let floor = value.floor();
    if (value - floor) == 0.5 {
        if (floor as i64) % 2 == 0 { floor } else { floor + 1.0 }
    } else {
        value.round()
    }
}

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// Python's `repr()` for the strings this module formats into reason text.
fn is_combining(ch: char) -> bool {
    let cp = ch as u32;
    COMBINING_RANGES
        .iter()
        .any(|&(lo, hi)| lo <= cp && cp <= hi)
}

fn identifier_re() -> &'static Regex {
    // The Python reference uses `(?<![\w-])[\w-]*(?:[.@][\w-]+)+`. The lookbehind only stops a
    // match from starting inside a run, and a match always consumes to the end of the run, so
    // leftmost-first scanning already starts at run starts. The lookbehind is therefore dropped:
    // the `regex` crate does not support it and it removes no match.
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\w-]*(?:[.@][\w-]+)+").expect("identifier regex"))
}

/// `lang._JOINED`: a whitespace token holding an identifier or a slash compound.
fn has_joined_identifier(token: &str) -> bool {
    let chars: Vec<char> = token.chars().collect();
    chars.windows(3).any(|window| {
        is_py_alnum(window[0])
            && matches!(window[1], '.' | '_' | '/' | '\\')
            && is_py_alnum(window[2])
    })
}

/// `lang._LETTER_RUN` substitution: all-caps runs of two or more letters become a space.
fn drop_acronym_runs(text: &str) -> String {
    fn flush(run: &mut String, out: &mut String) {
        if run.chars().count() >= 2 && py_isupper(run) {
            out.push(' ');
        } else {
            out.push_str(run);
        }
        run.clear();
    }

    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for ch in text.chars() {
        if is_py_word_char(ch) {
            run.push(ch);
        } else {
            flush(&mut run, &mut out);
            out.push(ch);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// `lang._CODE_LINE`: code syntax (`=`, `;`, braces, brackets) or a call `name(`.
fn is_code_line(text: &str) -> bool {
    let mut previous_is_word = false;
    for ch in text.chars() {
        if matches!(ch, '=' | ';' | '{' | '}' | '[' | ']') {
            return true;
        }
        if ch == '(' && previous_is_word {
            return true;
        }
        previous_is_word = is_py_alnum(ch) || ch == '_';
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plain_english_is_english() {
        let det = analyse(&json!("Please summarise this support ticket for the customer."));
        assert_eq!(det.script, "latin");
        assert!(det.is_english, "{det:?}");
    }

    #[test]
    fn non_latin_scripts_are_multilingual() {
        for text in ["यह अनुरोध हिंदी में लिखा गया है", "이 요청은 한국어로 작성되었습니다", "この依頼は日本語で書かれています"] {
            let det = analyse(&json!(text));
            assert_ne!(det.script, "latin", "{text}");
            assert!(!det.is_english, "{text}");
        }
    }
}

// Generated from laya/lang.py (script ranges, stopword lists, diacritics). Do not edit by hand.
pub(crate) static SCRIPT_RANGES: &[(&str, &[(u32, u32)])] = &[
    ("greek", &[(0x0370, 0x03FF), (0x1F00, 0x1FFF)]),
    ("cyrillic", &[(0x0400, 0x052F), (0x2DE0, 0x2DFF), (0xA640, 0xA69F)]),
    ("armenian", &[(0x0530, 0x058F)]),
    ("hebrew", &[(0x0590, 0x05FF)]),
    ("arabic", &[(0x0600, 0x06FF), (0x0750, 0x077F), (0x08A0, 0x08FF), (0xFB50, 0xFDFF), (0xFE70, 0xFEFF)]),
    ("devanagari", &[(0x0900, 0x097F), (0xA8E0, 0xA8FF)]),
    ("bengali", &[(0x0980, 0x09FF)]),
    ("gurmukhi", &[(0x0A00, 0x0A7F)]),
    ("gujarati", &[(0x0A80, 0x0AFF)]),
    ("oriya", &[(0x0B00, 0x0B7F)]),
    ("tamil", &[(0x0B80, 0x0BFF)]),
    ("telugu", &[(0x0C00, 0x0C7F)]),
    ("kannada", &[(0x0C80, 0x0CFF)]),
    ("malayalam", &[(0x0D00, 0x0D7F)]),
    ("sinhala", &[(0x0D80, 0x0DFF)]),
    ("thai", &[(0x0E00, 0x0E7F)]),
    ("lao", &[(0x0E80, 0x0EFF)]),
    ("tibetan", &[(0x0F00, 0x0FFF)]),
    ("myanmar", &[(0x1000, 0x109F)]),
    ("georgian", &[(0x10A0, 0x10FF)]),
    ("ethiopic", &[(0x1200, 0x137F)]),
    ("khmer", &[(0x1780, 0x17FF)]),
    ("hangul", &[(0x1100, 0x11FF), (0x3130, 0x318F), (0xAC00, 0xD7AF)]),
    ("kana", &[(0x3040, 0x309F), (0x30A0, 0x30FF), (0x31F0, 0x31FF)]),
    ("han", &[(0x3400, 0x4DBF), (0x4E00, 0x9FFF), (0xF900, 0xFAFF)]),
];

pub(crate) static STOP_WORDS: &[(&str, &[&str])] = &[
    ("en", &[
        "and", "are", "as", "at", "be", "but", "can", "for", "from", "has", "have", "i", "in",
        "is", "it", "not", "of", "on", "please", "that", "the", "their", "there", "this", "to",
        "was", "we", "were", "what", "which", "will", "with", "would", "you",
    ]),
    ("fr", &[
        "alors", "au", "aux", "avec", "bien", "bonjour", "ce", "ces", "cette", "comment", "dans",
        "des", "deux", "dois", "doit", "donc", "du", "elle", "elles", "est", "et", "fait", "fois",
        "il", "ils", "je", "jour", "jours", "la", "le", "les", "ma", "mais", "merci", "mes",
        "mois", "mon", "nous", "ont", "ou", "pas", "peut", "peux", "plus", "pour", "pourquoi",
        "quand", "que", "qui", "sa", "ses", "sont", "sur", "ta", "tes", "ton", "tous", "tout",
        "toute", "trois", "très", "tu", "une", "veut", "veux", "vous", "être",
    ]),
    ("de", &[
        "aber", "auch", "auf", "aus", "bei", "bitte", "das", "dem", "den", "der", "dich", "die",
        "diese", "diesen", "dieser", "dieses", "dir", "ein", "eine", "einem", "einen", "einer",
        "für", "gibt", "habe", "haben", "heute", "ich", "im", "in", "ist", "jetzt", "kann",
        "kannst", "mein", "meine", "meinem", "meinen", "meiner", "mich", "mir", "mit", "nach",
        "nicht", "noch", "oder", "sich", "sind", "und", "uns", "von", "wann", "was", "welche",
        "werden", "wie", "wir", "wird", "wo", "wurde", "zu", "zum", "zur",
    ]),
    ("es", &[
        "al", "algo", "aquí", "aunque", "como", "con", "cuando", "del", "donde", "dos", "el",
        "entre", "es", "esa", "ese", "eso", "esta", "este", "esto", "está", "fue", "fueron",
        "gracias", "han", "hay", "hemos", "hoy", "la", "las", "le", "les", "lo", "los", "mi",
        "muy", "más", "nada", "necesito", "ni", "nos", "para", "pero", "por", "porque", "puede",
        "pueden", "que", "quiero", "se", "ser", "sobre", "son", "su", "sus", "también", "tengo",
        "tiene", "tienen", "todo", "tres", "tu", "un", "una", "y", "ya",
    ]),
    ("pt", &[
        "agora", "ainda", "alguem", "alguém", "ali", "antes", "ao", "aos", "aqui", "as", "até",
        "boa", "cadê", "com", "como", "consigo", "da", "das", "depois", "deu", "do", "dois", "dos",
        "e", "em", "entao", "então", "era", "esta", "estamos", "estava", "este", "estou", "está",
        "eu", "ficou", "fiz", "foi", "gostaria", "hoje", "isso", "isto", "ja", "já", "mais", "mas",
        "meu", "meus", "minha", "minhas", "muito", "na", "nada", "nao", "nas", "nenhum", "nenhuma",
        "ninguem", "ninguém", "noite", "nos", "nossa", "nosso", "não", "o", "obrigada", "obrigado",
        "olá", "onde", "ontem", "os", "para", "pela", "pelo", "pode", "podem", "por", "porque",
        "pra", "preciso", "quando", "que", "quero", "sao", "se", "ser", "seu", "sou", "sua", "são",
        "tambem", "também", "tarde", "tem", "tenho", "três", "tudo", "tá", "um", "uma", "vc",
        "vcs", "voce", "voces", "você", "vocês", "é",
    ]),
    ("it", &[
        "abbiamo", "adesso", "agli", "alla", "alle", "anche", "ancora", "avete", "che", "ci",
        "ciao", "col", "come", "con", "da", "dagli", "dal", "dalla", "dallo", "degli", "dei",
        "del", "della", "delle", "dello", "deve", "devo", "devono", "di", "dove", "e", "ed", "era",
        "fra", "già", "gli", "grazie", "ha", "hai", "hanno", "ho", "ieri", "il", "la", "le", "lo",
        "mai", "mi", "mia", "mio", "molto", "ne", "negli", "nel", "nell", "nella", "non", "o",
        "oggi", "per", "perche", "più", "poco", "quando", "questa", "questo", "scusa", "sempre",
        "si", "sono", "stata", "stato", "su", "sua", "sul", "sulla", "sulle", "tra", "tuo", "un",
        "una", "uno", "voglio", "vorrei", "è",
    ]),
    ("nl", &[
        "aan", "dat", "deze", "door", "een", "het", "is", "maar", "met", "naar", "niet", "ook",
        "op", "te", "van", "voor", "worden", "wordt", "zijn",
    ]),
    ("ro", &[
        "aceasta", "această", "acest", "acesta", "acum", "ale", "care", "dar", "din", "după",
        "este", "foarte", "fost", "fără", "lui", "mi", "nu", "pentru", "până", "sunt", "să",
        "trebuie", "vreau", "vă", "în", "și", "ți",
    ]),
    ("bn", &[
        "abar", "ajke", "akhon", "amader", "amake", "amar", "ami", "amra", "apnake", "apnar",
        "apnara", "apni", "ar", "asbe", "bhai", "bhalo", "bolte", "bolun", "chai", "chaina",
        "dhonnobad", "dilam", "dite", "diye", "diyechi", "dorkar", "duibar", "ei", "eita", "ekbar",
        "ekhon", "ekhono", "ekta", "ferot", "geche", "gese", "hobe", "hocche", "hoise", "hoye",
        "hoyeche", "hoyni", "jabe", "jodi", "jonno", "kalke", "keno", "keu", "kharap", "khub",
        "ki", "kibhabe", "kichu", "kintu", "kivabe", "kobe", "kokhon", "korbo", "korchi", "kore",
        "koreche", "korechi", "koren", "korlam", "korsi", "korte", "korun", "kothay", "koto",
        "lagbe", "moddhe", "nai", "niye", "oi", "oita", "onek", "ota", "pabo", "paini", "parben",
        "parbo", "parchi", "parchina", "peyechi", "sathe", "shathe", "shob", "shomossa", "somossa",
        "tader", "tahole", "taka", "theke", "tomake", "tomar", "tomra", "tumi", "valo",
    ]),
    ("az", &[
        "amma", "ancaq", "artiq", "artıq", "bir", "biz", "bu", "cox", "daha", "deyil", "də",
        "eger", "görə", "həm", "hər", "ile", "ilə", "isə", "kimi", "lakin", "mən", "nə", "olan",
        "olmasa", "olub", "onlar", "siz", "sonra", "sən", "ucun", "var", "ve", "və", "yalniz",
        "yalnız", "yox", "yoxdur", "çox", "üçün", "əgər",
    ]),
];

pub(crate) static SHARED_WORDS: &[&str] = &[
    "as", "como", "con", "da", "das", "del", "dois", "dos", "e", "era", "esta", "este", "está", "il", "in", "is", "la", "le", "les", "lo", "mais", "mi", "nada", "nos", "o", "para", "por", "porque", "quando", "que", "se", "ser", "su", "sua", "tu", "un", "una", "was",
];

pub(crate) static EN_ONLY_WORDS: &[&str] = &[
    "and", "are", "at", "be", "but", "can", "for", "from", "has", "have", "i", "it", "not", "of", "on", "please", "that", "the", "their", "there", "this", "to", "we", "were", "what", "which", "will", "with", "would", "you",
];

pub(crate) static NON_EN_DIACRITICS: &[char] = &[
    '\u{00DF}', '\u{00E0}', '\u{00E1}', '\u{00E2}', '\u{00E3}', '\u{00E4}', '\u{00E5}', '\u{00E6}', '\u{00E7}', '\u{00E8}', '\u{00E9}', '\u{00EA}', '\u{00EB}', '\u{00EC}', '\u{00ED}', '\u{00EE}', '\u{00EF}', '\u{00F1}', '\u{00F2}', '\u{00F3}', '\u{00F4}', '\u{00F5}', '\u{00F6}', '\u{00F8}', '\u{00F9}', '\u{00FA}', '\u{00FB}', '\u{00FC}', '\u{00FD}', '\u{00FF}', '\u{0101}', '\u{0103}', '\u{0105}', '\u{0107}', '\u{010D}', '\u{010F}', '\u{0111}', '\u{0113}', '\u{0119}', '\u{011B}', '\u{011F}', '\u{0123}', '\u{012B}', '\u{0131}', '\u{0137}', '\u{013C}', '\u{0142}', '\u{0144}', '\u{0146}', '\u{0148}', '\u{0151}', '\u{0153}', '\u{0159}', '\u{015B}', '\u{015F}', '\u{0161}', '\u{0163}', '\u{0165}', '\u{016B}', '\u{016F}', '\u{0171}', '\u{017A}', '\u{017C}', '\u{017E}', '\u{0219}', '\u{021B}', '\u{0259}',
];
// Code points Rust's `char::is_alphabetic` (Unicode `Alphabetic`) accepts but Python's
// `str.isalpha` (general category L*) rejects: combining marks, letter numbers and the handful
// of alphabetic symbols. Generated by comparing the two on the full code-point range; `Cn`
// code points newly assigned in Rust's newer Unicode tables are excluded.
pub(crate) static EXTRA_ALPHABETIC_RANGES: &[(u32, u32)] = &[
    (0x0345, 0x0345), (0x0363, 0x036F), (0x05B0, 0x05BD), (0x05BF, 0x05BF), (0x05C1, 0x05C2),
    (0x05C4, 0x05C5), (0x05C7, 0x05C7), (0x0610, 0x061A), (0x064B, 0x0657), (0x0659, 0x065F),
    (0x0670, 0x0670), (0x06D6, 0x06DC), (0x06E1, 0x06E4), (0x06E7, 0x06E8), (0x06ED, 0x06ED),
    (0x0711, 0x0711), (0x0730, 0x073F), (0x07A6, 0x07B0), (0x0816, 0x0817), (0x081B, 0x0823),
    (0x0825, 0x0827), (0x0829, 0x082C), (0x08D4, 0x08DF), (0x08E3, 0x08E9), (0x08F0, 0x0903),
    (0x093A, 0x093B), (0x093E, 0x094C), (0x094E, 0x094F), (0x0955, 0x0957), (0x0962, 0x0963),
    (0x0981, 0x0983), (0x09BE, 0x09C4), (0x09C7, 0x09C8), (0x09CB, 0x09CC), (0x09D7, 0x09D7),
    (0x09E2, 0x09E3), (0x0A01, 0x0A03), (0x0A3E, 0x0A42), (0x0A47, 0x0A48), (0x0A4B, 0x0A4C),
    (0x0A51, 0x0A51), (0x0A70, 0x0A71), (0x0A75, 0x0A75), (0x0A81, 0x0A83), (0x0ABE, 0x0AC5),
    (0x0AC7, 0x0AC9), (0x0ACB, 0x0ACC), (0x0AE2, 0x0AE3), (0x0AFA, 0x0AFC), (0x0B01, 0x0B03),
    (0x0B3E, 0x0B44), (0x0B47, 0x0B48), (0x0B4B, 0x0B4C), (0x0B56, 0x0B57), (0x0B62, 0x0B63),
    (0x0B82, 0x0B82), (0x0BBE, 0x0BC2), (0x0BC6, 0x0BC8), (0x0BCA, 0x0BCC), (0x0BD7, 0x0BD7),
    (0x0C00, 0x0C04), (0x0C3E, 0x0C44), (0x0C46, 0x0C48), (0x0C4A, 0x0C4C), (0x0C55, 0x0C56),
    (0x0C62, 0x0C63), (0x0C81, 0x0C83), (0x0CBE, 0x0CC4), (0x0CC6, 0x0CC8), (0x0CCA, 0x0CCC),
    (0x0CD5, 0x0CD6), (0x0CE2, 0x0CE3), (0x0CF3, 0x0CF3), (0x0D00, 0x0D03), (0x0D3E, 0x0D44),
    (0x0D46, 0x0D48), (0x0D4A, 0x0D4C), (0x0D57, 0x0D57), (0x0D62, 0x0D63), (0x0D81, 0x0D83),
    (0x0DCF, 0x0DD4), (0x0DD6, 0x0DD6), (0x0DD8, 0x0DDF), (0x0DF2, 0x0DF3), (0x0E31, 0x0E31),
    (0x0E34, 0x0E3A), (0x0E4D, 0x0E4D), (0x0EB1, 0x0EB1), (0x0EB4, 0x0EB9), (0x0EBB, 0x0EBC),
    (0x0ECD, 0x0ECD), (0x0F71, 0x0F83), (0x0F8D, 0x0F97), (0x0F99, 0x0FBC), (0x102B, 0x1036),
    (0x1038, 0x1038), (0x103B, 0x103E), (0x1056, 0x1059), (0x105E, 0x1060), (0x1062, 0x1064),
    (0x1067, 0x106D), (0x1071, 0x1074), (0x1082, 0x108D), (0x108F, 0x108F), (0x109A, 0x109D),
    (0x16EE, 0x16F0), (0x1712, 0x1713), (0x1732, 0x1733), (0x1752, 0x1753), (0x1772, 0x1773),
    (0x17B6, 0x17C8), (0x1885, 0x1886), (0x18A9, 0x18A9), (0x1920, 0x192B), (0x1930, 0x1938),
    (0x1A17, 0x1A1B), (0x1A55, 0x1A5E), (0x1A61, 0x1A74), (0x1ABF, 0x1AC0), (0x1ACC, 0x1ACE),
    (0x1B00, 0x1B04), (0x1B35, 0x1B43), (0x1B80, 0x1B82), (0x1BA1, 0x1BA9), (0x1BAC, 0x1BAD),
    (0x1BE7, 0x1BF1), (0x1C24, 0x1C36), (0x1DD3, 0x1DF4), (0x2160, 0x2182), (0x2185, 0x2188),
    (0x24B6, 0x24E9), (0x2DE0, 0x2DFF), (0x3007, 0x3007), (0x3021, 0x3029), (0x3038, 0x303A),
    (0xA674, 0xA67B), (0xA69E, 0xA69F), (0xA6E6, 0xA6EF), (0xA802, 0xA802), (0xA80B, 0xA80B),
    (0xA823, 0xA827), (0xA880, 0xA881), (0xA8B4, 0xA8C3), (0xA8C5, 0xA8C5), (0xA8FF, 0xA8FF),
    (0xA926, 0xA92A), (0xA947, 0xA952), (0xA980, 0xA983), (0xA9B4, 0xA9BF), (0xA9E5, 0xA9E5),
    (0xAA29, 0xAA36), (0xAA43, 0xAA43), (0xAA4C, 0xAA4D), (0xAA7B, 0xAA7D), (0xAAB0, 0xAAB0),
    (0xAAB2, 0xAAB4), (0xAAB7, 0xAAB8), (0xAABE, 0xAABE), (0xAAEB, 0xAAEF), (0xAAF5, 0xAAF5),
    (0xABE3, 0xABEA), (0xFB1E, 0xFB1E), (0x10140, 0x10174), (0x10341, 0x10341), (0x1034A, 0x1034A),
    (0x10376, 0x1037A), (0x103D1, 0x103D5), (0x10A01, 0x10A03), (0x10A05, 0x10A06),
    (0x10A0C, 0x10A0F), (0x10D24, 0x10D27), (0x10EAB, 0x10EAC), (0x11000, 0x11002),
    (0x11038, 0x11045), (0x11073, 0x11074), (0x11080, 0x11082), (0x110B0, 0x110B8),
    (0x110C2, 0x110C2), (0x11100, 0x11102), (0x11127, 0x11132), (0x11145, 0x11146),
    (0x11180, 0x11182), (0x111B3, 0x111BF), (0x111CE, 0x111CF), (0x1122C, 0x11234),
    (0x11237, 0x11237), (0x1123E, 0x1123E), (0x11241, 0x11241), (0x112DF, 0x112E8),
    (0x11300, 0x11303), (0x1133E, 0x11344), (0x11347, 0x11348), (0x1134B, 0x1134C),
    (0x11357, 0x11357), (0x11362, 0x11363), (0x11435, 0x11441), (0x11443, 0x11445),
    (0x114B0, 0x114C1), (0x115AF, 0x115B5), (0x115B8, 0x115BE), (0x115DC, 0x115DD),
    (0x11630, 0x1163E), (0x11640, 0x11640), (0x116AB, 0x116B5), (0x1171D, 0x1172A),
    (0x1182C, 0x11838), (0x11930, 0x11935), (0x11937, 0x11938), (0x1193B, 0x1193C),
    (0x11940, 0x11940), (0x11942, 0x11942), (0x119D1, 0x119D7), (0x119DA, 0x119DF),
    (0x119E4, 0x119E4), (0x11A01, 0x11A0A), (0x11A35, 0x11A39), (0x11A3B, 0x11A3E),
    (0x11A51, 0x11A5B), (0x11A8A, 0x11A97), (0x11C2F, 0x11C36), (0x11C38, 0x11C3E),
    (0x11C92, 0x11CA7), (0x11CA9, 0x11CB6), (0x11D31, 0x11D36), (0x11D3A, 0x11D3A),
    (0x11D3C, 0x11D3D), (0x11D3F, 0x11D41), (0x11D43, 0x11D43), (0x11D47, 0x11D47),
    (0x11D8A, 0x11D8E), (0x11D90, 0x11D91), (0x11D93, 0x11D96), (0x11EF3, 0x11EF6),
    (0x11F00, 0x11F01), (0x11F03, 0x11F03), (0x11F34, 0x11F3A), (0x11F3E, 0x11F40),
    (0x12400, 0x1246E), (0x16F4F, 0x16F4F), (0x16F51, 0x16F87), (0x16F8F, 0x16F92),
    (0x16FF0, 0x16FF1), (0x1BC9E, 0x1BC9E), (0x1E000, 0x1E006), (0x1E008, 0x1E018),
    (0x1E01B, 0x1E021), (0x1E023, 0x1E024), (0x1E026, 0x1E02A), (0x1E08F, 0x1E08F),
    (0x1E947, 0x1E947), (0x1F130, 0x1F149), (0x1F150, 0x1F169), (0x1F170, 0x1F189),
];
// Code points with a non-zero canonical combining class (`unicodedata.combining`), generated
// from Python's unicodedata. `lang._non_latin_words` skips these so an accent never splits a word.
pub(crate) static COMBINING_RANGES: &[(u32, u32)] = &[
    (0x0300, 0x034E), (0x0350, 0x036F), (0x0483, 0x0487), (0x0591, 0x05BD), (0x05BF, 0x05BF),
    (0x05C1, 0x05C2), (0x05C4, 0x05C5), (0x05C7, 0x05C7), (0x0610, 0x061A), (0x064B, 0x065F),
    (0x0670, 0x0670), (0x06D6, 0x06DC), (0x06DF, 0x06E4), (0x06E7, 0x06E8), (0x06EA, 0x06ED),
    (0x0711, 0x0711), (0x0730, 0x074A), (0x07EB, 0x07F3), (0x07FD, 0x07FD), (0x0816, 0x0819),
    (0x081B, 0x0823), (0x0825, 0x0827), (0x0829, 0x082D), (0x0859, 0x085B), (0x0898, 0x089F),
    (0x08CA, 0x08E1), (0x08E3, 0x08FF), (0x093C, 0x093C), (0x094D, 0x094D), (0x0951, 0x0954),
    (0x09BC, 0x09BC), (0x09CD, 0x09CD), (0x09FE, 0x09FE), (0x0A3C, 0x0A3C), (0x0A4D, 0x0A4D),
    (0x0ABC, 0x0ABC), (0x0ACD, 0x0ACD), (0x0B3C, 0x0B3C), (0x0B4D, 0x0B4D), (0x0BCD, 0x0BCD),
    (0x0C3C, 0x0C3C), (0x0C4D, 0x0C4D), (0x0C55, 0x0C56), (0x0CBC, 0x0CBC), (0x0CCD, 0x0CCD),
    (0x0D3B, 0x0D3C), (0x0D4D, 0x0D4D), (0x0DCA, 0x0DCA), (0x0E38, 0x0E3A), (0x0E48, 0x0E4B),
    (0x0EB8, 0x0EBA), (0x0EC8, 0x0ECB), (0x0F18, 0x0F19), (0x0F35, 0x0F35), (0x0F37, 0x0F37),
    (0x0F39, 0x0F39), (0x0F71, 0x0F72), (0x0F74, 0x0F74), (0x0F7A, 0x0F7D), (0x0F80, 0x0F80),
    (0x0F82, 0x0F84), (0x0F86, 0x0F87), (0x0FC6, 0x0FC6), (0x1037, 0x1037), (0x1039, 0x103A),
    (0x108D, 0x108D), (0x135D, 0x135F), (0x1714, 0x1715), (0x1734, 0x1734), (0x17D2, 0x17D2),
    (0x17DD, 0x17DD), (0x18A9, 0x18A9), (0x1939, 0x193B), (0x1A17, 0x1A18), (0x1A60, 0x1A60),
    (0x1A75, 0x1A7C), (0x1A7F, 0x1A7F), (0x1AB0, 0x1ABD), (0x1ABF, 0x1ACE), (0x1B34, 0x1B34),
    (0x1B44, 0x1B44), (0x1B6B, 0x1B73), (0x1BAA, 0x1BAB), (0x1BE6, 0x1BE6), (0x1BF2, 0x1BF3),
    (0x1C37, 0x1C37), (0x1CD0, 0x1CD2), (0x1CD4, 0x1CE0), (0x1CE2, 0x1CE8), (0x1CED, 0x1CED),
    (0x1CF4, 0x1CF4), (0x1CF8, 0x1CF9), (0x1DC0, 0x1DFF), (0x20D0, 0x20DC), (0x20E1, 0x20E1),
    (0x20E5, 0x20F0), (0x2CEF, 0x2CF1), (0x2D7F, 0x2D7F), (0x2DE0, 0x2DFF), (0x302A, 0x302F),
    (0x3099, 0x309A), (0xA66F, 0xA66F), (0xA674, 0xA67D), (0xA69E, 0xA69F), (0xA6F0, 0xA6F1),
    (0xA806, 0xA806), (0xA82C, 0xA82C), (0xA8C4, 0xA8C4), (0xA8E0, 0xA8F1), (0xA92B, 0xA92D),
    (0xA953, 0xA953), (0xA9B3, 0xA9B3), (0xA9C0, 0xA9C0), (0xAAB0, 0xAAB0), (0xAAB2, 0xAAB4),
    (0xAAB7, 0xAAB8), (0xAABE, 0xAABF), (0xAAC1, 0xAAC1), (0xAAF6, 0xAAF6), (0xABED, 0xABED),
    (0xFB1E, 0xFB1E), (0xFE20, 0xFE2F), (0x101FD, 0x101FD), (0x102E0, 0x102E0), (0x10376, 0x1037A),
    (0x10A0D, 0x10A0D), (0x10A0F, 0x10A0F), (0x10A38, 0x10A3A), (0x10A3F, 0x10A3F),
    (0x10AE5, 0x10AE6), (0x10D24, 0x10D27), (0x10EAB, 0x10EAC), (0x10EFD, 0x10EFF),
    (0x10F46, 0x10F50), (0x10F82, 0x10F85), (0x11046, 0x11046), (0x11070, 0x11070),
    (0x1107F, 0x1107F), (0x110B9, 0x110BA), (0x11100, 0x11102), (0x11133, 0x11134),
    (0x11173, 0x11173), (0x111C0, 0x111C0), (0x111CA, 0x111CA), (0x11235, 0x11236),
    (0x112E9, 0x112EA), (0x1133B, 0x1133C), (0x1134D, 0x1134D), (0x11366, 0x1136C),
    (0x11370, 0x11374), (0x11442, 0x11442), (0x11446, 0x11446), (0x1145E, 0x1145E),
    (0x114C2, 0x114C3), (0x115BF, 0x115C0), (0x1163F, 0x1163F), (0x116B6, 0x116B7),
    (0x1172B, 0x1172B), (0x11839, 0x1183A), (0x1193D, 0x1193E), (0x11943, 0x11943),
    (0x119E0, 0x119E0), (0x11A34, 0x11A34), (0x11A47, 0x11A47), (0x11A99, 0x11A99),
    (0x11C3F, 0x11C3F), (0x11D42, 0x11D42), (0x11D44, 0x11D45), (0x11D97, 0x11D97),
    (0x11F41, 0x11F42), (0x16AF0, 0x16AF4), (0x16B30, 0x16B36), (0x16FF0, 0x16FF1),
    (0x1BC9E, 0x1BC9E), (0x1D165, 0x1D169), (0x1D16D, 0x1D172), (0x1D17B, 0x1D182),
    (0x1D185, 0x1D18B), (0x1D1AA, 0x1D1AD), (0x1D242, 0x1D244), (0x1E000, 0x1E006),
    (0x1E008, 0x1E018), (0x1E01B, 0x1E021), (0x1E023, 0x1E024), (0x1E026, 0x1E02A),
    (0x1E08F, 0x1E08F), (0x1E130, 0x1E136), (0x1E2AE, 0x1E2AE), (0x1E2EC, 0x1E2EF),
    (0x1E4EC, 0x1E4EF), (0x1E8D0, 0x1E8D6), (0x1E944, 0x1E94A),
];

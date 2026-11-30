//! Email body cleaning, ported from `laya/email.py`.
//!
//! The markers cover English, Portuguese and Spanish mail clients, because the
//! router sends Portuguese and Spanish states to the multilingual checkpoint
//! and English-only markers silently made their cleaning a no-op.
//!
//! One construction differs from Python: `re` splits on `(?<=[.!?])\s+`, a
//! lookbehind the `regex` crate does not support. [`split_sentences`] performs
//! the same split by scanning characters. It keeps the same observable result
//! because every caller strips the pieces and rejoins with a single space.

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Default cap on the cleaned body, in characters.
pub const DEFAULT_MAX_CHARS: usize = 3000;

const DEVICE: &str = r"iphone|ipad|android|ios|celular|telemóvel|móvil|galaxy|smartphone|samsung|tablet|outlook|yahoo|mail|e-?mail|gmail|windows";

fn quote_headers() -> &'static [Regex] {
    static CELL: OnceLock<Vec<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        let patterns = [
            r"(?i)^\s*On .{0,300}wrote:\s*$",
            r"(?i)^\s*-{2,}\s*(Original|Forwarded) Message\s*-{2,}",
            r"(?i)^\s*-{2,}\s*(Mensagem (original|encaminhada)|Mensaje (original|reenviado))\s*-{2,}",
            r"^\s*_{8,}\s*$",
            // `From:`/`De:` open ordinary prose too, so each is only recognised
            // when an address follows.
            r"(?i)^\s*From:\s.*[@<]",
            r"(?i)^\s*De:\s.*[@<]",
        ];
        patterns
            .iter()
            .map(|pattern| Regex::new(pattern).expect("static quote-header pattern"))
            .collect()
    })
}

fn dated_attribution() -> &'static [Regex] {
    static CELL: OnceLock<Vec<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        let patterns = [
            // "Em resposta ao que você escreveu:" is body text; a client's
            // attribution always carries a date, checked separately.
            r"(?i)^\s*Em .{0,300}escreveu:\s*$",
            r"(?i)^\s*El .{0,300}escribi[óo]:\s*$",
        ];
        patterns
            .iter()
            .map(|pattern| Regex::new(pattern).expect("static attribution pattern"))
            .collect()
    })
}

/// A quote header, with the `(?=.*\d)` lookahead applied as a separate digit
/// test on the line (the `regex` crate has no lookaround).
fn is_quote_header(line: &str) -> bool {
    if quote_headers().iter().any(|pattern| pattern.is_match(line)) {
        return true;
    }
    let dated = dated_attribution()
        .iter()
        .any(|pattern| pattern.is_match(line));
    dated && line.chars().any(|ch| ch.is_ascii_digit())
}

fn attribution_head() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"(?i)^\s*(On|Em|El) ").expect("static attribution-head pattern")
    })
}

fn header_from_name() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| Regex::new(r"(?i)^\s*(De|From):\s+\S").expect("static from pattern"))
}

fn header_next() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"(?i)^\s*(Enviad[oa]( em| el)?:\s|Sent:\s|(Data|Fecha|Date):\s.*\d{4})")
            .expect("static header-next pattern")
    })
}

fn signature_markers() -> &'static [Regex] {
    static CELL: OnceLock<Vec<Regex>> = OnceLock::new();
    CELL.get_or_init(|| {
        let patterns = [
            r"^\s*--\s*$",
            // A closing line is a closing word plus punctuation and at most a
            // name: the closing words match case-insensitively, the name does
            // not, so `Regards, Łukasz` matches and `Thanks for the reply` does
            // not.
            r"^\s*(?i:best|kind|warmest|warm|many thanks|thanks|thank you|regards|cheers|sincerely)(?i:\s+(?:and|&)\s+regards|\s+(?:regards|wishes|again|in advance|a lot|so much|very much))?[\s,;:!.]*(?:[^\W\d_a-zß-öø-ÿ][\w'-]*[\s,.]*){0,3}$",
            r"(?i)^\s*sent from my (iphone|android|mobile|ipad)",
            // Portuguese/Spanish sign-offs match only on their own: "Obrigado
            // pelo retorno, mas ..." is a request, not a signature.
            r"(?i)^\s*(atenciosamente|att|abraços?|abs|um abraço|cordialmente|grat[oa]|(muito )?obrigad[oa]s?( desde já| pela atenção)?|(com os melhores )?cumprimentos|saudações|(un )?saludos?( cordiales)?|atentamente|(muchas )?gracias( de antemano)?)[\s,!.]*$",
        ];
        patterns
            .iter()
            .map(|pattern| Regex::new(pattern).expect("static signature pattern"))
            .collect()
    })
}

fn device_footer() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        let pattern = format!(
            r"(?i)^\s*((enviad[oa] (do|pelo|pela|via|desde|a partir do)( meu| minha| mi)?|sent from( my)?) ({DEVICE})( ({DEVICE}|para|for|no|na|\d+))*|(obter o|get) outlook (para|for) (ios|android))[\s.!]*$"
        );
        Regex::new(&pattern).expect("static device-footer pattern")
    })
}

fn disclaimer() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        let pattern = concat!(
            // English: tied to a disclaimer noun and a disclaimer tail. The
            // bare word matched any sentence that merely mentioned it, so
            // "Is this confidential?" was deleted whole. `[^.]` rather than
            // `[^.\n]`: a footer wraps, so "are\nconfidential" must still match.
            r"(\b(e-?mail|message|information|communication|transmission|contents?)\b[^.]{0,60}",
            r"\bconfidential\b[^.]{0,60}\b(intended|solely|addressee|recipient|privileged|",
            r"disclos|unauthori[sz]ed)|",
            r"\bconfidential\b[^.]{0,60}\b(and (may|is) (also )?privileged)|",
            r"if you (have )?received this (e-?mail|message) in error|",
            // Portuguese/Spanish: tied to "this message/e-mail" rather than the
            // bare word `confidencial`.
            r"\b(esta|este) (mensagem|e-?mail|mensaje|correo)\b[^.]{0,80}(confidencia|sigilos|privilegiad)|",
            r"\b(uso exclusivo|exclusivamente|únicamente|unicamente)\b[^.]{0,30}",
            r"(destinatári|destinatari|pessoa|persona|entidade|entidad)|",
            r"\b(recebeu|recebido|receber) (esta|este) (mensagem|e-?mail)\b[^.]{0,20} por (engano|erro)|",
            r"\b(ha recibido|recibió|recibe) (este|esta) (mensaje|correo)\b[^.]{0,20} por error|",
            // The "think before printing" footer, tied to its environmental
            // ending rather than to `antes de imprimir` alone.
            r"\bantes de imprimir\b[^.]{0,100}(meio ambiente|medio ambiente|natureza|planeta|realmente necess)|",
            r"\b(meio|medio) ambiente\b[^.]{0,30}antes de imprimir)"
        );
        Regex::new(&format!("(?i){pattern}")).expect("static disclaimer pattern")
    })
}

/// `_DISCLAIMER.search`: does this text contain disclaimer boilerplate?
pub fn is_disclaimer(text: &str) -> bool {
    disclaimer().is_match(text)
}

/// `_starts_new_sentence`: the first letter is uppercase, so the line is a
/// fresh sentence and not a wrapped continuation. Lines in uncased scripts
/// (CJK, Devanagari, ...) never start a new piece.
pub fn starts_new_sentence(line: &str) -> bool {
    line.chars()
        .find(|ch| ch.is_alphabetic())
        .is_some_and(char::is_uppercase)
}

/// `re.split(r"(?<=[.!?])\s+")`: split after `.`, `!` or `?` runs of
/// whitespace, keeping the punctuation with the left piece.
pub fn split_sentences(text: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut current = String::new();
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        current.push(ch);
        if !matches!(ch, '.' | '!' | '?') {
            continue;
        }
        let mut lookahead = chars.clone();
        let whitespace_run = lookahead
            .by_ref()
            .take_while(|(_, c)| c.is_whitespace())
            .count();
        if whitespace_run == 0 {
            continue;
        }
        for _ in 0..whitespace_run {
            chars.next();
        }
        pieces.push(std::mem::take(&mut current));
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

/// `_split_fused_lines`: split a boilerplate-positive sentence at
/// sentence-starting newlines.
///
/// An unpunctuated request line glued to a disclaimer line ("locked\nThis ...")
/// splits because the next line starts uppercase; a lowercase continuation
/// ("are\nconfidential") belongs to the same sentence, so a wrapped
/// boilerplate footer still drops whole.
pub fn split_fused_lines(sentence: &str) -> Vec<String> {
    if !sentence.contains('\n') {
        return vec![sentence.to_string()];
    }
    let mut pieces = Vec::new();
    let mut buffer = String::new();
    for line in sentence
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        if !buffer.is_empty() && starts_new_sentence(line) {
            pieces.push(std::mem::take(&mut buffer));
            buffer.push_str(line);
        } else if buffer.is_empty() {
            buffer.push_str(line);
        } else {
            buffer.push(' ');
            buffer.push_str(line);
        }
    }
    if !buffer.is_empty() {
        pieces.push(buffer);
    }
    pieces
}

/// `_strip_disclaimer`: drop boilerplate from one paragraph.
///
/// A paragraph is dropped whole only when *every* sentence is boilerplate.
/// A footer that runs on without a blank line used to take the sender's actual
/// request with it, which is worse than leaving one boilerplate line behind.
pub fn strip_disclaimer(paragraph: &str) -> String {
    let pattern = disclaimer();
    if !pattern.is_match(paragraph) {
        return paragraph.to_string();
    }
    let parts: Vec<String> = split_sentences(paragraph)
        .into_iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    let mut pieces: Vec<String> = Vec::new();
    for part in parts {
        if pattern.is_match(&part) {
            pieces.extend(split_fused_lines(&part));
        } else {
            pieces.push(part);
        }
    }
    pieces
        .into_iter()
        .filter(|piece| !pattern.is_match(piece))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `clean_email_body`: remove quoted history, signatures and disclaimers, then
/// cap the result at `max_chars` characters.
pub fn clean_email_body(body: &str, max_chars: usize) -> String {
    // Python replaces both line-ending conventions and the literal two-character
    // sequence `\n` that some clients double-escape.
    let text = body
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace("\\n", "\n");

    // Bound regex work before the expensive patterns: `_DISCLAIMER` alternations
    // grow with input length and only `max_chars` are ever returned.
    let budget = max_chars.saturating_mul(4);
    let text: String = text.chars().take(budget).collect();

    let source: Vec<&str> = text.split('\n').collect();
    let mut lines: Vec<&str> = Vec::new();
    for (index, line) in source.iter().enumerate() {
        let line = *line;
        if !lines.is_empty() && is_quote_header(line) {
            break;
        }
        if !lines.is_empty()
            && header_from_name().is_match(line)
            && index + 1 < source.len()
            && header_next().is_match(source[index + 1])
        {
            break;
        }
        if !lines.is_empty() && is_attribution_tail(line) {
            if let Some(previous) = lines.last() {
                if is_attribution_head(previous) {
                    lines.pop();
                }
            }
            break;
        }
        if line.trim_start().starts_with('>') {
            continue;
        }
        lines.push(line.trim_end());
    }

    // A signature or device footer can only be cut in the tail 40% of the body,
    // and never in the last eight lines; the first line is always kept.
    let line_count = lines.len();
    let mut cut = line_count;
    if line_count >= 2 {
        let start = (((line_count as f64) * 0.6) as i64)
            .min(line_count as i64 - 8)
            .max(1) as usize;
        for (index, line) in lines.iter().enumerate().skip(start) {
            let length = line.trim().chars().count();
            if (length <= 40
                && signature_markers()
                    .iter()
                    .any(|pattern| pattern.is_match(line)))
                || (length <= 60 && device_footer().is_match(line))
            {
                cut = index;
                break;
            }
        }
    }
    lines.truncate(cut);

    let paragraphs: Vec<String> = split_paragraphs(&lines.join("\n"))
        .into_iter()
        .map(|paragraph| strip_disclaimer(&paragraph))
        .collect();
    let joined = paragraphs
        .iter()
        .map(|paragraph| paragraph.trim())
        .filter(|paragraph| !paragraph.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let collapsed = collapse_spaces(&joined);
    collapsed.chars().take(max_chars).collect()
}

/// `re.split(r"\n\s*\n", text)`.
fn split_paragraphs(text: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\n' {
            current.push(ch);
            continue;
        }
        // A newline starts a paragraph break when only whitespace follows up to
        // the next newline.
        let mut lookahead = chars.clone();
        let mut consumed = 0;
        let mut breaks = false;
        while let Some(next) = lookahead.next() {
            consumed += 1;
            if next == '\n' {
                breaks = true;
                break;
            }
            if !next.is_whitespace() {
                break;
            }
        }
        if breaks {
            paragraphs.push(std::mem::take(&mut current));
            for _ in 0..consumed {
                chars.next();
            }
        } else {
            current.push(ch);
        }
    }
    paragraphs.push(current);
    paragraphs
}

/// `re.sub(r"[ \t]+", " ", text)`.
fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous_space = false;
    for ch in text.chars() {
        if ch == ' ' || ch == '\t' {
            if !previous_space {
                out.push(' ');
            }
            previous_space = true;
        } else {
            out.push(ch);
            previous_space = false;
        }
    }
    out
}

/// `_ATTRIBUTION_TAIL`, minus the `(?=.*\d)` lookahead: the address and verb
/// still have to be on the line, and the digit test is applied separately.
fn is_attribution_tail(line: &str) -> bool {
    static CELL: OnceLock<Regex> = OnceLock::new();
    let pattern = CELL.get_or_init(|| {
        Regex::new(r"(?i)^\s*.{0,300}\S@\S+\s+(wrote|escreveu|escribi[óo]):\s*$")
            .expect("static attribution-tail pattern")
    });
    pattern.is_match(line)
}

/// `_ATTRIBUTION_HEAD = r"^\s*(On|Em|El) (?=.*\d)"`: the head line and a digit
/// anywhere after it. Used only to drop the head when the tail already cut.
fn is_attribution_head(line: &str) -> bool {
    attribution_head().is_match(line) && line.chars().any(|ch| ch.is_ascii_digit())
}

/// The classified state, field-for-field with `email_state`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailState {
    pub subject: String,
    pub body: String,
    #[serde(rename = "from", skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
}

/// `email_state`: a clean state dictionary for email classification.
pub fn email_state(subject: &str, body: &str, sender: Option<&str>, clean: bool) -> EmailState {
    EmailState {
        subject: subject.trim().to_string(),
        body: if clean {
            clean_email_body(body, DEFAULT_MAX_CHARS)
        } else {
            body.to_string()
        },
        sender: sender.filter(|value| !value.is_empty()).map(str::to_string),
    }
}

/// `email_state(..., **extra)`: extra keys are attached when non-null, in the
/// same position Python's `dict.update` places them.
pub fn email_state_with_extra(
    subject: &str,
    body: &str,
    sender: Option<&str>,
    clean: bool,
    extra: &Map<String, Value>,
) -> Map<String, Value> {
    let state = email_state(subject, body, sender, clean);
    let mut out = Map::new();
    out.insert("subject".to_string(), Value::String(state.subject));
    out.insert("body".to_string(), Value::String(state.body));
    if let Some(sender) = state.sender {
        out.insert("from".to_string(), Value::String(sender));
    }
    for (key, value) in extra {
        if !value.is_null() {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drops_the_quoted_history_after_an_attribution() {
        let body = "Can you send the invoice?\n\nOn Mon, 5 May 2025, Ana wrote:\n> old thread\n";
        assert_eq!(
            clean_email_body(body, DEFAULT_MAX_CHARS),
            "Can you send the invoice?"
        );
    }

    #[test]
    fn a_portuguese_attribution_without_a_date_is_prose() {
        let body = "Em resposta ao que você escreveu: obrigado.\nSegunda linha.";
        let cleaned = clean_email_body(body, DEFAULT_MAX_CHARS);
        assert!(cleaned.contains("Em resposta ao que você escreveu"));
        assert!(cleaned.contains("Segunda linha."));
    }

    #[test]
    fn keeps_the_request_and_drops_the_disclaimer() {
        let body = "My account is locked\nThis e-mail is confidential and intended solely for the addressee.";
        let cleaned = clean_email_body(body, DEFAULT_MAX_CHARS);
        assert_eq!(cleaned, "My account is locked");
    }

    #[test]
    fn a_request_that_mentions_confidentiality_survives() {
        let body = "Is this confidential?\n\nI need a refund.";
        assert_eq!(
            clean_email_body(body, DEFAULT_MAX_CHARS),
            "Is this confidential?\n\nI need a refund."
        );
    }

    #[test]
    fn signature_and_device_footer_are_cut() {
        let body = "Please deploy the fix.\n\nThanks,\nJohn\nSent from my iPhone";
        assert_eq!(
            clean_email_body(body, DEFAULT_MAX_CHARS),
            "Please deploy the fix."
        );
    }

    #[test]
    fn literal_escaped_newlines_are_normalised() {
        assert_eq!(
            clean_email_body("line one\\nline two", DEFAULT_MAX_CHARS),
            "line one\nline two"
        );
    }

    #[test]
    fn sentence_split_keeps_punctuation() {
        assert_eq!(
            split_sentences("One. Two!  Three?\nFour"),
            ["One.", "Two!", "Three?", "Four"]
        );
    }

    #[test]
    fn fused_line_split_only_at_uppercase() {
        assert_eq!(
            split_fused_lines("locked\nThis is a footer"),
            ["locked", "This is a footer"]
        );
        assert_eq!(split_fused_lines("are\nconfidential"), ["are confidential"]);
    }

    #[test]
    fn email_state_trims_and_cleans() {
        let state = email_state(
            "  Invoice  ",
            "Hi\n\nThanks,\nAna",
            Some("ana@example.com"),
            true,
        );
        assert_eq!(state.subject, "Invoice");
        assert_eq!(state.body, "Hi");
        assert_eq!(state.sender.as_deref(), Some("ana@example.com"));

        let raw = email_state("s", "  raw\r\nbody", Some(""), false);
        assert_eq!(raw.body, "  raw\r\nbody");
        assert_eq!(raw.sender, None);
    }

    #[test]
    fn extra_keys_skip_nulls() {
        let extra = json!({ "priority": "high", "thread": null })
            .as_object()
            .expect("object")
            .clone();
        let state = email_state_with_extra("s", "b", Some("a@b"), false, &extra);
        assert_eq!(state.get("priority"), Some(&Value::String("high".into())));
        assert!(!state.contains_key("thread"));
    }
}

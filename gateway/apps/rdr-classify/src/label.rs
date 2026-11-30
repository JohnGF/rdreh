//! `--label` and `--label-report`: judge routing against human labels.
//!
//! Agreement with the classifier cannot show which router is right, so these
//! commands collect a label for each turn the routers could score differently
//! and report how each one did.
//!
//! The candidates are the classifier, the rules and always-free. A turn where
//! all three say free cannot separate them, so it is not asked. The screen shows
//! only the prompt, in an order taken from its hash, so the label stays blind.
//!
//! Labels live apart from the shadow log and hold a hash of the prompt, never
//! its text. The last label for a prompt wins, so a session can stop and resume.

use crate::replay::{TIERS, Turn, rank, read_turns};
use rdr_gateway::routing::rules::RuleSet;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const SKIP: &str = "skip";

pub fn default_labels_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".local/state/laya/tier_labels.jsonl"))
}

/// FNV-1a: stable across Rust releases, unlike `DefaultHasher`, so old labels keep matching.
fn key(prompt: &str) -> String {
    let hash = prompt.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    format!("{hash:016x}")
}

/// One entry per prompt (latest wins), dropping empty prompts and all-free turns.
fn contested(turns: Vec<Turn>) -> (Vec<Turn>, usize) {
    let mut by_prompt: HashMap<String, Turn> = HashMap::new();
    for turn in turns.into_iter().filter(|t| !t.prompt.is_empty()) {
        by_prompt.insert(turn.prompt.clone(), turn);
    }
    let unique = by_prompt.len();
    let mut queue: Vec<Turn> = by_prompt.into_values().filter(|t| t.model != "free" || t.now != "free").collect();
    queue.sort_by_key(|t| key(&t.prompt));
    let all_free = unique - queue.len();
    (queue, all_free)
}

fn read_labels(path: &Path) -> Result<HashMap<String, String>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut labels = HashMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if let (Some(k), Some(label)) = (v["key"].as_str(), v["label"].as_str()) {
            labels.insert(k.to_string(), label.to_string());
        }
    }
    Ok(labels)
}

/// Logged prompts can hold terminal escapes; they must not reach the screen.
fn printable(prompt: &str) -> String {
    prompt.chars().map(|c| if c.is_control() && c != '\n' && c != '\t' { '·' } else { c }).collect()
}

/// Asks about each unlabelled turn and appends answers to `sink`. Returns how many it recorded.
fn session(
    queue: &[Turn],
    labels: &mut HashMap<String, String>,
    sink: &mut impl Write,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> std::io::Result<usize> {
    let pending: Vec<&Turn> = queue.iter().filter(|t| !labels.contains_key(&key(&t.prompt))).collect();
    let done_before = queue.len() - pending.len();
    let mut recorded = 0;
    let mut i = 0;
    while i < pending.len() {
        let turn = pending[i];
        writeln!(out, "\n[{}/{}]", done_before + i + 1, queue.len())?;
        writeln!(out, "{}", printable(&turn.prompt))?;
        if let Some(len) = turn.len.filter(|n| *n > turn.prompt.len()) {
            writeln!(out, "... (cut in the log, {len} bytes in full)")?;
        }
        write!(out, "[f]ree [n]ormal [b]rain [s]kip [u]ndo [q]uit > ")?;
        out.flush()?;

        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let label = match line.trim().to_ascii_lowercase().as_str() {
            "f" | "free" => "free",
            "n" | "normal" => "normal",
            "b" | "brain" => "brain",
            "s" | "skip" => SKIP,
            "q" | "quit" => break,
            "u" | "undo" => {
                if i == 0 {
                    writeln!(out, "nothing to undo in this session")?;
                } else {
                    i -= 1;
                }
                continue;
            }
            _ => {
                writeln!(out, "type f, n, b, s, u or q")?;
                continue;
            }
        };
        let k = key(&turn.prompt);
        writeln!(sink, "{}", json!({ "key": k, "label": label }))?;
        sink.flush()?;
        labels.insert(k, label.to_string());
        recorded += 1;
        i += 1;
    }
    Ok(recorded)
}

pub fn run_label(log: &Path, rules: &RuleSet, labels_path: &Path) -> Result<(), String> {
    let (turns, _) = read_turns(log, rules)?;
    let (queue, all_free) = contested(turns);
    let mut labels = read_labels(labels_path)?;
    let open = queue.iter().filter(|t| !labels.contains_key(&key(&t.prompt))).count();
    println!("{} contested prompts, {open} still to label ({all_free} all-free prompts are not asked).", queue.len());
    println!("Pick the cheapest tier that would do this turn well:");
    println!("  free    lookups, explanations, small one-off answers");
    println!("  normal  everyday coding and debugging");
    println!("  brain   hard reasoning, design, or a problem that resists normal debugging");
    println!("Skip anything you cannot judge from the prompt alone. Answers save as you go.");

    if let Some(dir) = labels_path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut sink = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(labels_path)
        .map_err(|e| format!("{}: {e}", labels_path.display()))?;
    let stdin = std::io::stdin();
    let recorded = session(&queue, &mut labels, &mut sink, &mut stdin.lock(), &mut std::io::stdout())
        .map_err(|e| e.to_string())?;
    let left = queue.iter().filter(|t| !labels.contains_key(&key(&t.prompt))).count();
    println!("\nsaved {recorded} labels to {}; {left} left.", labels_path.display());
    if left == 0 {
        println!("Now run --label-report with the same log.");
    }
    Ok(())
}

#[derive(Default, Debug, PartialEq)]
struct Score {
    right: usize,
    under: usize,
    over: usize,
    /// Labelled brain, routed free: the most expensive mistake.
    brain_to_free: usize,
}

fn score(rows: &[(&str, &str)]) -> Score {
    let mut s = Score::default();
    for (pick, label) in rows {
        match rank(pick).cmp(&rank(label)) {
            std::cmp::Ordering::Equal => s.right += 1,
            std::cmp::Ordering::Less => s.under += 1,
            std::cmp::Ordering::Greater => s.over += 1,
        }
        if *pick == TIERS[0] && *label == TIERS[2] {
            s.brain_to_free += 1;
        }
    }
    s
}

/// Two-sided exact sign test: could a split this lopsided come from a coin flip?
fn sign_test(a: usize, b: usize) -> f64 {
    let n = a + b;
    let mut term = 0.5f64.powi(n as i32);
    let mut tail = term;
    for i in 0..a.min(b) {
        term *= (n - i) as f64 / (i + 1) as f64;
        tail += term;
    }
    (2.0 * tail).min(1.0)
}

/// Prints who wins on the turns where exactly one of the two got the label right.
fn head_to_head(out: &mut impl Write, a: (&str, &[&str]), b: (&str, &[&str]), labels: &[&str]) -> std::io::Result<()> {
    let wins = |x: &[&str], y: &[&str]| labels.iter().enumerate().filter(|(i, l)| x[*i] == **l && y[*i] != **l).count();
    let (wa, wb) = (wins(a.1, b.1), wins(b.1, a.1));
    writeln!(out, "  {:<11} {wa:>3}   {:<11} {wb:>3}   p={:.3}", a.0, b.0, sign_test(wa, wb))
}

fn report(queue: &[Turn], labels: &HashMap<String, String>, all_free: usize, out: &mut impl Write) -> std::io::Result<()> {
    let (mut model, mut rules, mut label_col) = (Vec::new(), Vec::new(), Vec::new());
    let (mut skipped, mut open) = (0, 0);
    for turn in queue {
        match labels.get(&key(&turn.prompt)).map(String::as_str) {
            None => open += 1,
            Some(l) if TIERS.contains(&l) => {
                model.push(turn.model.as_str());
                rules.push(turn.now);
                label_col.push(l);
            }
            Some(_) => skipped += 1,
        }
    }
    let free = vec![TIERS[0]; label_col.len()];
    let n = label_col.len();

    writeln!(out, "scored {n} of {} contested prompts ({skipped} skipped, {open} not labelled yet)", queue.len())?;
    writeln!(out, "{all_free} all-free prompts are left out: they cannot separate these routers, so \"right\" is not overall accuracy")?;
    if open > 0 {
        writeln!(out, "labelling is unfinished: reading these scores now can bias the rest")?;
    }
    if n == 0 {
        return Ok(());
    }
    writeln!(out, "\n{:<12} {:>7} {:>7} {:>7} {:>12}", "router", "right", "under", "over", "brain->free")?;
    for (name, picks) in [("classifier", &model), ("rules", &rules), ("always-free", &free)] {
        let rows: Vec<(&str, &str)> = picks.iter().copied().zip(label_col.iter().copied()).collect();
        let s = score(&rows);
        writeln!(out, "{name:<12} {:>7} {:>7} {:>7} {:>12}", s.right, s.under, s.over, s.brain_to_free)?;
    }
    writeln!(out, "\nturns only one of the pair got right (small p: unlikely to be chance):")?;
    head_to_head(out, ("classifier", &model), ("rules", &rules), &label_col)?;
    head_to_head(out, ("classifier", &model), ("always-free", &free), &label_col)?;
    head_to_head(out, ("rules", &rules), ("always-free", &free), &label_col)?;
    Ok(())
}

pub fn run_report(log: &Path, rules: &RuleSet, labels_path: &Path) -> Result<(), String> {
    let (turns, _) = read_turns(log, rules)?;
    let (queue, all_free) = contested(turns);
    let labels = read_labels(labels_path)?;
    report(&queue, &labels, all_free, &mut std::io::stdout()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn turn(prompt: &str, model: &str, now: &'static str) -> Turn {
        Turn { model: model.into(), was: now.into(), now, why: "secret-why", prompt: prompt.into(), len: Some(prompt.len()) }
    }

    fn run_session(queue: &[Turn], labels: &mut HashMap<String, String>, typed: &str) -> (String, String) {
        let (mut sink, mut out) = (Vec::new(), Vec::new());
        session(queue, labels, &mut sink, &mut Cursor::new(typed.as_bytes().to_vec()), &mut out).unwrap();
        (String::from_utf8(sink).unwrap(), String::from_utf8(out).unwrap())
    }

    #[test]
    fn only_turns_that_can_separate_the_routers_are_asked() {
        let (queue, all_free) = contested(vec![
            turn("", "normal", "free"),
            turn("both free", "free", "free"),
            turn("agreed normal", "normal", "normal"),
            turn("split", "free", "normal"),
            turn("split", "free", "normal"),
        ]);
        let mut prompts: Vec<&str> = queue.iter().map(|t| t.prompt.as_str()).collect();
        prompts.sort();
        assert_eq!(prompts, ["agreed normal", "split"]);
        assert_eq!(all_free, 1);
    }

    #[test]
    fn the_screen_never_shows_either_pick() {
        let queue = [turn("the prompt", "brain", "normal")];
        let (_, out) = run_session(&queue, &mut HashMap::new(), "q\n");
        assert!(out.contains("the prompt"));
        assert!(!out.contains("secret-why"));
        assert!(!out.to_lowercase().contains("classifier"));
        assert!(!out.contains("rules"));
    }

    #[test]
    fn labels_hold_a_hash_not_the_prompt() {
        let queue = [turn("private text", "free", "normal")];
        let (sink, _) = run_session(&queue, &mut HashMap::new(), "n\n");
        assert!(!sink.contains("private text"));
        assert!(sink.contains(&key("private text")));
    }

    #[test]
    fn a_session_resumes_and_stops_at_end_of_input() {
        let queue = [turn("a", "free", "normal"), turn("b", "free", "normal")];
        let mut labels = HashMap::from([(key("a"), "free".to_string())]);
        let (_, out) = run_session(&queue, &mut labels, "");
        assert!(out.contains("[2/2]"));
        assert_eq!(labels.len(), 1);
    }

    #[test]
    fn an_unknown_answer_asks_again() {
        let queue = [turn("a", "free", "normal")];
        let mut labels = HashMap::new();
        run_session(&queue, &mut labels, "x\nf\n");
        assert_eq!(labels[&key("a")], "free");
    }

    #[test]
    fn undo_lets_the_last_answer_change() {
        let queue = [turn("a", "free", "normal"), turn("b", "free", "normal")];
        let mut labels = HashMap::new();
        let (sink, _) = run_session(&queue, &mut labels, "f\nu\nb\nq\n");
        assert_eq!(labels[&key("a")], "brain");
        assert_eq!(sink.lines().count(), 2);
    }


    #[test]
    fn escapes_in_a_logged_prompt_do_not_reach_the_terminal() {
        assert_eq!(printable("a\x1b[2Jb\nc"), "a·[2Jb\nc");
    }

    #[test]
    fn a_later_label_replaces_an_earlier_one() {
        let dir = std::env::temp_dir().join(format!("rdr-label-test-{}", std::process::id()));
        std::fs::write(&dir, "{\"key\":\"k\",\"label\":\"free\"}\nnot json\n{\"key\":\"k\",\"label\":\"brain\"}\n").unwrap();
        let labels = read_labels(&dir).unwrap();
        std::fs::remove_file(&dir).unwrap();
        assert_eq!(labels["k"], "brain");
    }

    #[test]
    fn score_separates_cheap_mistakes_from_expensive_ones() {
        let s = score(&[("free", "free"), ("free", "brain"), ("free", "normal"), ("brain", "normal")]);
        assert_eq!(s, Score { right: 1, under: 2, over: 1, brain_to_free: 1 });
    }

    #[test]
    fn sign_test_matches_known_values() {
        assert!((sign_test(6, 0) - 0.03125).abs() < 1e-9);
        assert!((sign_test(0, 6) - 0.03125).abs() < 1e-9);
        assert!((sign_test(1, 1) - 1.0).abs() < 1e-9);
        assert!((sign_test(0, 0) - 1.0).abs() < 1e-9);
        assert!((sign_test(8, 2) - 0.109375).abs() < 1e-9);
    }

    #[test]
    fn the_report_scores_all_three_routers_and_flags_unfinished_work() {
        let queue = [turn("a", "normal", "free"), turn("b", "free", "normal"), turn("c", "normal", "normal")];
        let labels = HashMap::from([(key("a"), "normal".to_string()), (key("b"), SKIP.to_string())]);
        let mut out = Vec::new();
        report(&queue, &labels, 5, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("scored 1 of 3 contested prompts (1 skipped, 1 not labelled yet)"), "{text}");
        assert!(text.contains("labelling is unfinished"), "{text}");
        assert!(text.contains("always-free"), "{text}");
    }
}

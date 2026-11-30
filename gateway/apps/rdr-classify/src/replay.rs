//! `--replay`: re-scores the proxy's shadow log with a rules set, so an edit to
//! the word lists can be judged before the proxy runs it.
//!
//! The classifier's logged pick is the reference. A turn the rules used to get
//! right and now miss is "broken"; one they used to miss and now get is "fixed".

use rdr_gateway::routing::rules::RuleSet;
use serde_json::Value;
use std::path::Path;

pub(crate) const TIERS: [&str; 3] = ["free", "normal", "brain"];

pub(crate) fn rank(tier: &str) -> usize {
    TIERS.iter().position(|x| *x == tier).unwrap_or(1)
}

pub(crate) struct Turn {
    pub model: String,
    pub was: String,
    pub now: &'static str,
    pub why: &'static str,
    pub prompt: String,
    pub len: Option<usize>,
}

/// Reads the shadow log and re-scores each turn; also returns the unreadable line count.
pub(crate) fn read_turns(log: &Path, rules: &RuleSet) -> Result<(Vec<Turn>, usize), String> {
    let text = std::fs::read_to_string(log).map_err(|e| format!("{}: {e}", log.display()))?;
    let mut turns = Vec::new();
    let mut skipped = 0;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            skipped += 1;
            continue;
        };
        let (Some(model), Some(was), Some(prompt)) = (v["model"].as_str(), v["rules"].as_str(), v["prompt"].as_str())
        else {
            skipped += 1;
            continue;
        };
        let len = v["len"].as_u64().map(|n| n as usize);
        let r = rules.tier_with_len(prompt, len);
        turns.push(Turn { model: model.into(), was: was.into(), now: r.tier, why: r.why, prompt: prompt.into(), len });
    }
    Ok((turns, skipped))
}

pub fn run(log: &Path, rules: &RuleSet, rules_label: &str, show: usize) -> Result<(), String> {
    let (turns, skipped) = read_turns(log, rules)?;
    if turns.is_empty() {
        return Err(format!("{}: no shadow turns to replay", log.display()));
    }

    let n = turns.len();
    let pct = |k: usize| 100.0 * k as f64 / n as f64;
    let agreed_before = turns.iter().filter(|t| t.model == t.was).count();
    let agreed_now = turns.iter().filter(|t| t.model == t.now).count();
    let fixed: Vec<&Turn> = turns.iter().filter(|t| t.model != t.was && t.model == t.now).collect();
    let broken: Vec<&Turn> = turns.iter().filter(|t| t.model == t.was && t.model != t.now).collect();

    println!("replayed {n} turns from {} with {rules_label}", log.display());
    if skipped > 0 {
        println!("skipped {skipped} unreadable lines");
    }
    if agreed_before == 0 {
        println!("note: no logged turn agreed; an older log holds only disagreements, so \"broken\" cannot show");
    }
    println!("agreement  logged {:.1}%  ->  now {:.1}%   (fixed {}, broken {})", pct(agreed_before), pct(agreed_now), fixed.len(), broken.len());

    // Under-routing (rules cheaper than the classifier) is the costly mistake.
    let under = turns.iter().filter(|t| rank(t.now) < rank(&t.model)).count();
    println!("rules cheaper than the classifier on {under} turns ({:.1}%)", pct(under));

    println!("\nclassifier \\ rules  {:>7}{:>7}{:>7}", TIERS[0], TIERS[1], TIERS[2]);
    for m in TIERS {
        let row: Vec<usize> = TIERS.iter().map(|r| turns.iter().filter(|t| t.model == m && t.now == *r).count()).collect();
        println!("{m:>18}  {:>7}{:>7}{:>7}", row[0], row[1], row[2]);
    }

    let head = |p: &str| p.replace('\n', " ").chars().take(110).collect::<String>();
    let list = |title: &str, items: &[&Turn]| {
        if items.is_empty() {
            return;
        }
        println!("\n{title} ({}):", items.len());
        for t in items.iter().take(show) {
            println!("  model={:<6} rules={:<6} {:<15} | {}", t.model, t.now, format!("({})", t.why), head(&t.prompt));
        }
    };
    list("broken", &broken);
    list("fixed", &fixed);
    // Worst first: the classifier wanted brain and the rules went cheaper.
    let mut still: Vec<&Turn> = turns.iter().filter(|t| t.model != t.now).collect();
    still.sort_by_key(|t| std::cmp::Reverse(rank(&t.model) as i32 - rank(t.now) as i32));
    list("still disagree", &still);
    Ok(())
}

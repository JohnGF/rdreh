//! `rdr-classify` — offline tier-classification console.
//!
//! Loads the embedded System 1 ONNX model and prints the raw rubric scores
//! plus the tier each gate would choose. Used to calibrate thresholds and to
//! inspect why a prompt routes where it does.
//!
//! Usage:
//!   cargo run --release --bin rdr-classify -- "prompt one" "prompt two"
//!   cargo run --release --bin rdr-classify -- --json "prompt"
//!   cargo run --release --bin rdr-classify -- --compare "prompt"   # old gate, live gate and keyword rules
//!   cargo run --release --bin rdr-classify -- --dump-rules > ~/.config/laya/rules.toml
//!   cargo run --release --bin rdr-classify -- --replay ~/.local/state/laya/tier_shadow.jsonl [--rules FILE]
//!   cargo run --release --bin rdr-classify -- --label ~/.local/state/laya/tier_shadow.jsonl [--labels FILE]
//!   cargo run --release --bin rdr-classify -- --label-report ~/.local/state/laya/tier_shadow.jsonl
//!
//! Requires ORT_DYLIB_PATH (see rdr-proxy.service), except for `--dump-rules`,
//! `--replay`, `--label` and `--label-report`, which never load the model.

mod label;
mod replay;

use rdr_gateway::routing::neural::{load_embedded_model, score_embedded, score_embedded_timed, TierGate};
use rdr_gateway::routing::rules::{self, RuleSet};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut json = false;
    let mut compare = false;
    let mut bench: Option<usize> = None;
    let mut gap_ms: u64 = 0;
    let mut rules_file: Option<String> = None;
    let mut replay_log: Option<String> = None;
    let mut label_log: Option<String> = None;
    let mut report_log: Option<String> = None;
    let mut labels_file: Option<String> = None;
    let mut dump_rules = false;
    let mut show: usize = 20;
    let mut prompts: Vec<String> = Vec::new();

    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--compare" => compare = true,
            "--bench" => bench = it.next().and_then(|v| v.parse().ok()),
            "--gap" => gap_ms = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            "--rules" => rules_file = it.next().cloned(),
            "--replay" => replay_log = it.next().cloned(),
            "--label" => label_log = it.next().cloned(),
            "--label-report" => report_log = it.next().cloned(),
            "--labels" => labels_file = it.next().cloned(),
            "--dump-rules" => dump_rules = true,
            "--show" => show = it.next().and_then(|v| v.parse().ok()).unwrap_or(show),
            "-h" | "--help" => {
                println!("Laya offline tier-classification console\n");
                println!("Usage: rdr-classify [--json] [--compare] \"prompt\" [\"prompt\" ...]");
                println!("       rdr-classify --bench N \"prompt\"");
                println!("       rdr-classify --replay LOG [--rules FILE] [--show N]");
                println!("       rdr-classify --label LOG [--rules FILE] [--labels FILE]");
                println!("       rdr-classify --label-report LOG [--rules FILE] [--labels FILE]");
                println!("       rdr-classify --dump-rules [--rules FILE]\n");
                println!("Options:");
                println!("  -h, --help   Print this help menu and exit");
                println!("  --json       Emit one JSON object per prompt");
                println!("  --compare    Also print the pre-recalibration gate's and the keyword rules' tiers");
                println!("  --bench N    Time N scoring passes of one prompt (warm-up excluded)");
                println!("  --gap MS     With --bench: idle MS between passes, like sporadic live traffic");
                println!("  --replay LOG Re-score the proxy's shadow log with the rules; prints agreement, fixed and broken turns");
                println!("  --label LOG  Label the contested turns of a shadow log by hand, without seeing either pick");
                println!("  --label-report LOG  Score the classifier, the rules and always-free against those labels");
                println!("  --labels FILE  Label file (default: ~/.local/state/laya/tier_labels.jsonl)");
                println!("  --rules FILE Rules TOML for --replay/--label/--label-report/--dump-rules (default: LAYA_RULES_FILE or ~/.config/laya/rules.toml)");
                println!("  --show N     Turns listed per section in --replay (default 20)");
                println!("  --dump-rules Print the rules as TOML, a starting point for a rules file");
                return;
            }
            _ if arg.starts_with("--") => {}
            _ => prompts.push(arg.clone()),
        }
    }

    if dump_rules || replay_log.is_some() || label_log.is_some() || report_log.is_some() {
        // An explicit --rules must exist; the default path may be absent.
        let explicit = rules_file.is_some();
        let (set, label) = match rules_file.map(std::path::PathBuf::from).or_else(rules::rules_path) {
            Some(path) if explicit || path.exists() => match RuleSet::load(&path) {
                Ok(set) => (set, format!("rules from {}", path.display())),
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            },
            _ => (RuleSet::default(), "the built-in rules".to_string()),
        };
        if dump_rules {
            print!("{}", set.to_toml());
        }
        if let Some(log) = replay_log
            && let Err(e) = replay::run(std::path::Path::new(&log), &set, &label, show)
        {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        if label_log.is_some() || report_log.is_some() {
            let Some(labels) = labels_file.map(std::path::PathBuf::from).or_else(label::default_labels_path) else {
                eprintln!("error: no label file: pass --labels FILE or set HOME");
                std::process::exit(1);
            };
            let result = match (label_log, report_log) {
                (Some(log), _) => label::run_label(std::path::Path::new(&log), &set, &labels),
                (_, Some(log)) => label::run_report(std::path::Path::new(&log), &set, &labels),
                _ => Ok(()),
            };
            if let Err(e) = result {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if prompts.is_empty() {
        eprintln!("usage: rdr-classify [--json] [--compare] \"prompt\" [\"prompt\" ...]");
        std::process::exit(2);
    }

    let Some(model) = load_embedded_model() else {
        eprintln!("error: embedded ONNX model not available (check model_assets/)");
        std::process::exit(1);
    };

    if let Some(n) = bench {
        let prompt = &prompts[0];
        let _ = score_embedded(&model, prompt);
        let mut times = Vec::with_capacity(n);
        let (mut tok_ms, mut run_ms) = (0.0, 0.0);
        for _ in 0..n {
            std::thread::sleep(std::time::Duration::from_millis(gap_ms));
            let start = Instant::now();
            let Some((_, timing)) = score_embedded_timed(&model, prompt) else {
                eprintln!("error: scoring failed for: {}", prompt);
                std::process::exit(1);
            };
            times.push(start.elapsed().as_secs_f64() * 1000.0);
            tok_ms += timing.tokenize.as_secs_f64() * 1000.0;
            run_ms += timing.run.as_secs_f64() * 1000.0;
        }
        times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mean: f64 = times.iter().sum::<f64>() / times.len() as f64;
        println!(
            "bench n={} mean={:.1}ms (tok={:.2}ms run={:.1}ms) min={:.1}ms p50={:.1}ms max={:.1}ms threads={} state_tokens={} state_tail={} device={:?}",
            n,
            mean,
            tok_ms / n as f64,
            run_ms / n as f64,
            times[0],
            times[times.len() / 2],
            times[times.len() - 1],
            model.intra_threads,
            model.state_tokens,
            model.state_tail_tokens,
            model.device,
        );
        return;
    }

    let live = TierGate::default();
    // The pre-recalibration behaviour, kept for side-by-side comparison.
    let legacy = TierGate {
        brain_abs: 0.60,
        brain_margin: f32::INFINITY,
        heavy_abs: 0.75,
        max_entropy_for_escalation: f32::INFINITY,
        allow_heavy: live.allow_heavy,
    };

    for prompt in prompts {
        let Some(s) = score_embedded(&model, &prompt) else {
            eprintln!("error: scoring failed for: {}", prompt);
            continue;
        };
        let tier = live.decide(&s);
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "prompt": prompt,
                    "tier": tier,
                    "p_qa": s.p_qa,
                    "p_lite": s.p_lite,
                    "p_med": s.p_med,
                    "p_pro": s.p_pro,
                    "margin": s.hard_margin(),
                    "entropy": s.diff_entropy(),
                })
            );
        } else if compare {
            let rules = rdr_gateway::routing::rules::rule_tier(&prompt);
            println!(
                "legacy={:<6} new={:<6} rules={:<6} {:<12} | p_pro={:.3} margin={:+.3} H={:.3} | {}",
                legacy.decide(&s),
                tier,
                rules.tier,
                format!("({})", rules.why),
                s.p_pro,
                s.hard_margin(),
                s.diff_entropy(),
                prompt
            );
        } else {
            println!(
                "{:<6} p_pro={:.3} margin={:+.3} H={:.3} | {}",
                tier,
                s.p_pro,
                s.hard_margin(),
                s.diff_entropy(),
                prompt
            );
        }
    }
}

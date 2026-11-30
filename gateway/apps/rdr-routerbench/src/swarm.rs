//! `--swarm`: several agents at once against provider quotas that run out.
//!
//! Each agent resends a growing history and, like a coding harness, retries a
//! failed turn a set number of times (`--tries`). The mock enforces each host's quota, and the numbers
//! come from what it refused and billed.

use crate::mock::{Billed, Mock, Quotas};
use crate::replay::{cost, filler, switches, turn};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const AGENTS: usize = 8;
const TURNS: usize = 20;
const TURN_GAP: Duration = Duration::from_secs(4);
const RETRY_WAIT: Duration = Duration::from_secs(2);
const SYSTEM_CHARS: usize = 120_000;
const TURN_CHARS: usize = 8_000;

const MISTRAL: &str = "api.mistral.ai";

/// Requests per minute. `run.sh` declares the same numbers to the routers.
pub struct Swarm {
    pub name: &'static str,
    pub quotas: &'static [(&'static str, usize)],
    /// The first host's quota dies this long after the start.
    pub dies_after: Option<Duration>,
}

/// About 110 requests a minute of demand against each total below.
pub const SWARMS: [Swarm; 2] = [
    Swarm {
        name: "swarm_tight_quota",
        quotas: &[(MISTRAL, 30), ("api.deepseek.com", 20), ("generativelanguage.googleapis.com", 15), ("openrouter.ai", 15)],
        dies_after: None,
    },
    Swarm {
        name: "swarm_provider_dies",
        quotas: &[(MISTRAL, 40), ("api.deepseek.com", 30), ("generativelanguage.googleapis.com", 30), ("openrouter.ai", 30)],
        dies_after: Some(Duration::from_secs(30)),
    },
];

pub const HEADER: &str = "done/asked lost retries refused  hit%   cost switches  p95_s worst_s  agent_finish_s";

#[derive(Default)]
struct AgentResult {
    done: usize,
    lost: usize,
    retries: usize,
    turn_times: Vec<Duration>,
    finished: Duration,
}

async fn agent(id: usize, client: reqwest::Client, url: String, model: String, tries: usize, started: Instant) -> AgentResult {
    tokio::time::sleep(Duration::from_millis(500 * id as u64)).await;
    // Coding clients mark their stable prefix, and LiteLLM's cache routing looks for it.
    let mut history: Vec<Value> = vec![json!({
        "role": "system",
        "content": filler(&format!("agent-{id}"), SYSTEM_CHARS),
        "cache_control": { "type": "ephemeral" }
    })];
    let mut r = AgentResult::default();
    for t in 0..TURNS {
        history.push(json!({ "role": "user", "content": filler(&format!("a{id}t{t}"), TURN_CHARS) }));
        let turn_started = Instant::now();
        let mut reply = None;
        for attempt in 0..tries {
            reply = turn(&client, &url, &model, &history).await;
            if reply.is_some() {
                break;
            }
            if attempt + 1 < tries {
                r.retries += 1;
                tokio::time::sleep(RETRY_WAIT).await;
            }
        }
        r.turn_times.push(turn_started.elapsed());
        match reply {
            Some(text) => {
                history.push(json!({ "role": "assistant", "content": text }));
                r.done += 1;
            }
            None => {
                history.pop();
                r.lost += 1;
            }
        }
        tokio::time::sleep(TURN_GAP).await;
    }
    r.finished = started.elapsed();
    r
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn row(results: &[AgentResult], billed: &[Billed], refused: u64) -> String {
    let done: usize = results.iter().map(|r| r.done).sum();
    let lost: usize = results.iter().map(|r| r.lost).sum();
    let retries: usize = results.iter().map(|r| r.retries).sum();
    let mut times: Vec<Duration> = results.iter().flat_map(|r| r.turn_times.iter().copied()).collect();
    times.sort();
    let input: u64 = billed.iter().map(|b| b.input_tokens).sum();
    let cached: u64 = billed.iter().map(|b| b.cached_tokens).sum();
    let finish = |pick: fn(f64, f64) -> f64, start: f64| results.iter().map(|r| r.finished.as_secs_f64()).fold(start, pick);
    format!(
        "{done:>4}/{:<5} {lost:>4} {retries:>7} {refused:>7} {:>4.0}% {:>6.3} {:>8} {:>6.1} {:>7.1}  {:.0}-{:.0}",
        AGENTS * TURNS,
        100.0 * cached as f64 / input.max(1) as f64,
        cost(input, cached),
        switches(billed),
        percentile(&times, 0.95).as_secs_f64(),
        times.last().copied().unwrap_or_default().as_secs_f64(),
        finish(f64::min, f64::MAX),
        finish(f64::max, 0.0),
    )
}

pub async fn run(s: &Swarm, client: reqwest::Client, url: &str, model: &str, tries: usize, mock: Arc<Mock>) -> String {
    let started = Instant::now();
    let dead = s.dies_after.map(|after| (s.quotas[0].0, started + after));
    mock.set_quotas(Quotas::new(s.quotas, dead));
    let agents: Vec<_> = (0..AGENTS)
        .map(|id| tokio::spawn(agent(id, client.clone(), url.to_string(), model.to_string(), tries, started)))
        .collect();
    let mut results = Vec::new();
    for a in agents {
        results.push(a.await.unwrap_or_default());
    }
    row(&results, &mock.billed(), mock.refused())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_picks_from_the_sorted_list() {
        let times: Vec<Duration> = (1..=100).map(Duration::from_secs).collect();
        assert_eq!(percentile(&times, 0.95), Duration::from_secs(95));
        assert_eq!(percentile(&[], 0.95), Duration::ZERO);
    }

    #[test]
    fn the_row_totals_every_agent() {
        let a = AgentResult { done: 3, lost: 1, retries: 2, turn_times: vec![Duration::from_secs(1)], finished: Duration::from_secs(10) };
        let text = row(&[a], &[], 7);
        assert!(text.starts_with("   3/160"), "{text}");
        assert!(text.contains("  10-10"), "{text}");
    }

    #[test]
    fn demand_exceeds_the_tight_quota_and_fits_the_healthy_one() {
        let total = |s: &Swarm| s.quotas.iter().map(|q| q.1).sum::<usize>();
        let demand = AGENTS * 60 / TURN_GAP.as_secs() as usize;
        assert!(total(&SWARMS[0]) < demand);
        assert!(total(&SWARMS[1]) > demand);
    }
}

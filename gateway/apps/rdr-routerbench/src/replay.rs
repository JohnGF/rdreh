//! `--replay`: scripted multi-turn sessions, measured by what the mock bills.
//!
//! The sessions are synthetic, so they can be published. Each resends a growing
//! history, as a coding agent does, while the primary stays up or goes through a
//! short outage. The numbers come from the mock's simulated cache, never from
//! what the router reports.

use crate::mock::{Billed, Mock, Primary};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Illustrative prices per million input tokens; the ratio is what matters.
pub(crate) const PRICE_INPUT: f64 = 1.0;
pub(crate) const PRICE_CACHED: f64 = 0.1;
const SYSTEM_CHARS: usize = 120_000;
const TURN_CHARS: usize = 8_000;
const TURN_GAP: Duration = Duration::from_millis(500);

pub struct Session {
    pub name: &'static str,
    pub sessions: usize,
    pub turns: usize,
    /// At this turn of the first session, the primary refuses for this long.
    pub outage: Option<(usize, Duration)>,
}

pub const SESSIONS: [Session; 4] = [
    Session { name: "steady", sessions: 1, turns: 15, outage: None },
    Session { name: "blip_3s", sessions: 1, turns: 15, outage: Some((6, Duration::from_secs(3))) },
    Session { name: "outage_30s", sessions: 1, turns: 15, outage: Some((6, Duration::from_secs(30))) },
    Session { name: "two_agents_blip_3s", sessions: 2, turns: 10, outage: Some((4, Duration::from_secs(3))) },
];

pub const HEADER: &str = "input_tok  cached_tok   hit%  cost  switches  failed  wall_s  slowest_s";

/// Filler that differs per message, so no two messages share cached text by accident.
pub(crate) fn filler(tag: &str, chars: usize) -> String {
    let unit = format!("{tag} lorem ipsum dolor sit amet. ");
    unit.repeat(chars / unit.len() + 1).chars().take(chars).collect()
}

/// How often consecutive billed requests of one session changed provider.
pub(crate) fn switches(billed: &[Billed]) -> usize {
    let mut last: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let mut count = 0;
    for b in billed {
        if last.insert(&b.session, &b.host).is_some_and(|host| host != b.host) {
            count += 1;
        }
    }
    count
}

pub(crate) fn cost(input: u64, cached: u64) -> f64 {
    ((input - cached) as f64 * PRICE_INPUT + cached as f64 * PRICE_CACHED) / 1_000_000.0
}

pub(crate) async fn turn(client: &reqwest::Client, url: &str, model: &str, messages: &[Value]) -> Option<String> {
    let body = json!({ "model": model, "stream": true, "messages": messages });
    let request = client.post(url).bearer_auth("sk-bench").json(&body).send();
    let response = tokio::time::timeout(Duration::from_secs(90), request).await.ok()?.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut raw = String::new();
    let mut bytes = response.bytes_stream();
    while let Ok(Some(Ok(b))) = tokio::time::timeout(Duration::from_secs(90), bytes.next()).await {
        raw.push_str(&String::from_utf8_lossy(&b));
        if raw.contains("data: [DONE]") {
            break;
        }
    }
    let text: String = raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.strip_prefix("data:")?.trim()).ok())
        .filter_map(|v| v["choices"][0]["delta"]["content"].as_str().map(str::to_string))
        .collect();
    text.trim_end().ends_with("END").then_some(text)
}

pub async fn run(s: &Session, client: &reqwest::Client, url: &str, model: &str, mock: &Mock) -> String {
    let mut histories: Vec<Vec<Value>> = (0..s.sessions)
        .map(|i| vec![json!({ "role": "system", "content": filler(&format!("agent-{i}"), SYSTEM_CHARS) })])
        .collect();
    let started = Instant::now();
    let (mut failed, mut slowest) = (0, Duration::ZERO);
    for t in 0..s.turns {
        if let Some((at, length)) = s.outage
            && t == at
        {
            mock.set_primary(Primary::OutageUntil(Instant::now() + length));
        }
        for (i, history) in histories.iter_mut().enumerate() {
            history.push(json!({ "role": "user", "content": filler(&format!("a{i}t{t}"), TURN_CHARS) }));
            let turn_started = Instant::now();
            match turn(client, url, model, history).await {
                Some(text) => history.push(json!({ "role": "assistant", "content": text })),
                None => {
                    failed += 1;
                    history.pop();
                }
            }
            slowest = slowest.max(turn_started.elapsed());
            tokio::time::sleep(TURN_GAP).await;
        }
    }
    let billed = mock.billed();
    let input: u64 = billed.iter().map(|b| b.input_tokens).sum();
    let cached: u64 = billed.iter().map(|b| b.cached_tokens).sum();
    format!(
        "{input:>9}  {cached:>10}  {:>4.0}%  {:.3}  {:>8}  {failed:>6}  {:>6.1}  {:>9.1}",
        100.0 * cached as f64 / input.max(1) as f64,
        cost(input, cached),
        switches(&billed),
        started.elapsed().as_secs_f64(),
        slowest.as_secs_f64(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn billed(session: &str, host: &str) -> Billed {
        Billed { host: host.into(), session: session.into(), input_tokens: 1, cached_tokens: 0 }
    }

    #[test]
    fn switches_are_counted_per_session() {
        let log = [billed("s1", "a"), billed("s2", "b"), billed("s1", "a"), billed("s2", "a"), billed("s1", "b")];
        assert_eq!(switches(&log), 2);
    }

    #[test]
    fn cached_tokens_cost_a_tenth() {
        assert!((cost(1_000_000, 500_000) - 0.55).abs() < 1e-9);
    }

    #[test]
    fn filler_differs_between_tags_and_has_the_requested_size() {
        assert_eq!(filler("a", 100).len(), 100);
        assert_ne!(filler("a", 100), filler("b", 100));
    }
}

//! `--footprint`: what a router costs to keep running, from `/proc`.
//!
//! It samples the router and its child processes while idle, then during the
//! tight-quota swarm, so "worth running 24/7" has numbers behind it.

use crate::mock::Mock;
use crate::swarm;
use std::sync::Arc;
use std::time::{Duration, Instant};

const IDLE: Duration = Duration::from_secs(300);
const SETTLE: Duration = Duration::from_secs(20);
/// USER_HZ, 100 on every Linux target this bench runs on.
const TICKS_PER_SEC: f64 = 100.0;

pub const HEADER: &str = "idle_rss_mb idle_cpu%  peak_rss_mb load_cpu_s  cpu_ms/turn  | swarm";

#[derive(Clone, Copy, Default)]
struct Sample {
    rss_kb: u64,
    cpu_ticks: u64,
}

/// Parent pid and CPU ticks from `/proc/PID/stat`. The command name can hold
/// spaces and brackets, so fields are counted from its closing bracket.
fn parse_stat(stat: &str) -> Option<(u32, u64)> {
    let rest = &stat[stat.rfind(')')? + 2..];
    let fields: Vec<&str> = rest.split(' ').collect();
    let ppid = fields.get(1)?.parse().ok()?;
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((ppid, utime + stime))
}

fn parse_rss_kb(status: &str) -> u64 {
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

/// Totals `root` and every descendant.
fn sample(root: u32) -> Sample {
    let mut procs: Vec<(u32, u32, u64)> = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else { continue };
        if let Some((ppid, ticks)) = parse_stat(&stat) {
            procs.push((pid, ppid, ticks));
        }
    }
    let mut family = vec![root];
    let mut grew = true;
    while grew {
        grew = false;
        for (pid, ppid, _) in &procs {
            if family.contains(ppid) && !family.contains(pid) {
                family.push(*pid);
                grew = true;
            }
        }
    }
    let mut total = Sample::default();
    for (pid, _, ticks) in procs.iter().filter(|p| family.contains(&p.0)) {
        total.cpu_ticks += ticks;
        total.rss_kb += std::fs::read_to_string(format!("/proc/{pid}/status")).map_or(0, |s| parse_rss_kb(&s));
    }
    total
}

pub async fn run(pid: u32, client: reqwest::Client, url: &str, model: &str, tries: usize, mock: Arc<Mock>) -> String {
    tokio::time::sleep(SETTLE).await;
    let idle_start = sample(pid);
    let started = Instant::now();
    tokio::time::sleep(IDLE).await;
    let idle_end = sample(pid);
    let idle_cpu = (idle_end.cpu_ticks - idle_start.cpu_ticks) as f64 / TICKS_PER_SEC / started.elapsed().as_secs_f64() * 100.0;

    let load_start = sample(pid);
    let mut swarm_run = tokio::spawn({
        let (url, model) = (url.to_string(), model.to_string());
        async move { swarm::run(&swarm::SWARMS[0], client, &url, &model, tries, mock).await }
    });
    let mut peak = load_start.rss_kb;
    let row = loop {
        tokio::select! {
            done = &mut swarm_run => break done.unwrap_or_default(),
            _ = tokio::time::sleep(Duration::from_secs(1)) => peak = peak.max(sample(pid).rss_kb),
        }
    };
    let load_end = sample(pid);
    let load_cpu = (load_end.cpu_ticks - load_start.cpu_ticks) as f64 / TICKS_PER_SEC;
    let served: usize = row.split('/').next().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    format!(
        "{:>11} {idle_cpu:>8.2}%  {:>11} {load_cpu:>10.1}  {:>11.1}  | {row}",
        idle_end.rss_kb / 1024,
        peak / 1024,
        load_cpu * 1000.0 / served.max(1) as f64,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_parsing_survives_odd_command_names() {
        let line = "42 (we) ird (x)) S 7 42 42 0 -1 4194304 1 0 0 0 30 12 0 0 20 0 1 0 5 1 1";
        assert_eq!(parse_stat(line), Some((7, 42)));
    }

    #[test]
    fn rss_reads_the_status_line() {
        assert_eq!(parse_rss_kb("Name:\tx\nVmRSS:\t  2048 kB\nThreads:\t1\n"), 2048);
        assert_eq!(parse_rss_kb("Name:\tkernel\n"), 0);
    }
}

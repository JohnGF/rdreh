//! `rdr-routerbench`: black-box failure tests for an OpenAI-compatible router.
//!
//! It runs a mock of two providers, starts the router under test afresh for each
//! scenario, sends requests and scores only what a client can see. Nothing here
//! knows which router is running, so any router can be compared with the same
//! scenarios. See `wiki/rdr_router_bench.md` and `tests/router-bench/run.sh`.

mod footprint;
mod mock;
mod replay;
mod scenario;
mod swarm;

use scenario::{Grade, SCENARIOS};
use std::time::Duration;

struct Args {
    name: String,
    port: u16,
    mock_port: u16,
    model: String,
    only: Option<String>,
    replay: bool,
    swarm: bool,
    tries: usize,
    footprint: bool,
    command: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let (mut name, mut port, mut mock_port, mut model, mut only) = (None, None, 4911, None, None);
    let mut replay = false;
    let mut swarm = false;
    let mut tries = 5;
    let mut footprint = false;
    let mut it = std::env::args().skip(1);
    let mut command = Vec::new();
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--name" => name = Some(value()?),
            "--port" => port = Some(value()?.parse().map_err(|_| "bad --port")?),
            "--mock-port" => mock_port = value()?.parse().map_err(|_| "bad --mock-port")?,
            "--model" => model = Some(value()?),
            "--only" => only = Some(value()?),
            "--replay" => replay = true,
            "--swarm" => swarm = true,
            "--footprint" => footprint = true,
            "--tries" => tries = value()?.parse().map_err(|_| "bad --tries")?,
            "--" => {
                command = it.by_ref().collect();
                break;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if command.is_empty() {
        return Err("usage: rdr-routerbench --name N --port P --model M [--mock-port P] [--only SCENARIO] [--replay | --swarm [--tries N] | --footprint [--tries N]] -- ROUTER_COMMAND...".into());
    }
    Ok(Args {
        name: name.ok_or("--name is required")?,
        port: port.ok_or("--port is required")?,
        mock_port,
        model: model.ok_or("--model is required")?,
        only,
        replay,
        swarm,
        tries,
        footprint,
        command,
    })
}

/// Router output goes to `ROUTER_BENCH_LOG` when set, for finding out why a scenario failed.
fn router_log() -> std::process::Stdio {
    let file = std::env::var_os("ROUTER_BENCH_LOG")
        .and_then(|path| std::fs::OpenOptions::new().create(true).append(true).open(path).ok());
    file.map_or_else(std::process::Stdio::null, Into::into)
}

async fn wait_ready(port: u16) -> bool {
    for _ in 0..600 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

async fn start_router(args: &Args) -> tokio::process::Child {
    let child = tokio::process::Command::new(&args.command[0])
        .args(&args.command[1..])
        .stdout(router_log())
        .stderr(router_log())
        .kill_on_drop(true)
        .spawn();
    let child = child.unwrap_or_else(|e| {
        eprintln!("error: cannot start {}: {e}", args.command[0]);
        std::process::exit(1);
    });
    if !wait_ready(args.port).await {
        eprintln!("error: router never listened on port {}", args.port);
        std::process::exit(1);
    }
    child
}

#[tokio::main]
async fn main() {
    let args = parse_args().unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    let state = mock::spawn(args.mock_port).await;
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{}/v1/chat/completions", args.port);
    if args.footprint {
        println!("{:<26} {}", format!("router: {}", args.name), footprint::HEADER);
        state.reset(mock::Primary::StrictSchema);
        let mut child = start_router(&args).await;
        let pid = child.id().expect("router is running");
        let row = footprint::run(pid, client.clone(), &base, &args.model, args.tries, state.clone()).await;
        println!("{:<26} {row}", "footprint");
        let _ = child.kill().await;
        let _ = child.wait().await;
        return;
    }
    if args.swarm {
        println!("{:<26} {}", format!("router: {}", args.name), swarm::HEADER);
        for s in swarm::SWARMS.iter().filter(|s| args.only.as_deref().is_none_or(|o| o == s.name)) {
            state.reset(mock::Primary::StrictSchema);
            let mut child = start_router(&args).await;
            let row = swarm::run(s, client.clone(), &base, &args.model, args.tries, state.clone()).await;
            println!("{:<26} {row}", s.name);
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        return;
    }
    if args.replay {
        println!("{:<26} {}", format!("router: {}", args.name), replay::HEADER);
        for s in replay::SESSIONS.iter().filter(|s| args.only.as_deref().is_none_or(|o| o == s.name)) {
            state.reset(mock::Primary::StrictSchema);
            let mut child = start_router(&args).await;
            let row = replay::run(s, &client, &base, &args.model, &state).await;
            println!("{:<26} {row}", s.name);
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        return;
    }
    let (mut points, mut total, mut neutral_points, mut neutral_total) = (0.0, 0.0, 0.0, 0.0);

    println!("{:<26} {:<7} detail", format!("router: {}", args.name), "grade");
    for s in SCENARIOS.iter().filter(|s| args.only.as_deref().is_none_or(|o| o == s.name)) {
        state.reset(s.primary.clone());
        let mut child = start_router(&args).await;
        let (grade, detail) = scenario::run(s, &client, &base, &args.model, &state).await;
        println!("{:<26} {:<7} {detail}", s.name, grade.label());
        points += grade.points();
        total += 1.0;
        if !s.own_incident {
            neutral_points += grade.points();
            neutral_total += 1.0;
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    println!("score: {points:.1} of {total:.0} ({} = {})", Grade::Partial.label(), Grade::Partial.points());
    println!("without scenarios from Laya's own incidents: {neutral_points:.1} of {neutral_total:.0}");
}

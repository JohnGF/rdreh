//! Laya unified Rust gateway: OpenAI `/v1/chat/completions` and Anthropic
//! `/v1/messages` over the four-tier gatekeeper (free / normal / brain / heavy).
//!
//! Environment:
//!
//! * `LAYA_PROXY_PORT` — listen port (default 4000), bound to 127.0.0.1.
//! * `LAYA_SERVER_URL` — external routing daemon used by the fallback path.
//! * `LAYA_TIER_DEVICE` — `auto` (default), `cpu`, or `cuda` for the tier model.
//! * `LAYA_TIER_THREADS` — CPU intra-op threads (default 6).
//! * `LAYA_TIER_STATE_TOKENS` / `LAYA_TIER_STATE_TAIL` — prompt head/tail token
//!   caps (default 128 + 32).
//! * `LAYA_TIER_MODE` — `rules` (default), `shadow` or `model`; see `tier.rs`.
//! * `LAYA_RULES_FILE` — tier rules TOML; built-in rules when absent.
//! * `LAYA_PROVIDERS_FILE` — per-provider `enabled` switches; all enabled when absent.
//! * `LAYA_TIER_BATCH` — `0` runs the two classifier rubrics one at a time.
//!
//! Exit codes: 0 on `-h/--help/help`, and a panic (non-zero) if the listen
//! socket cannot be bound, matching the pre-split binary.

mod cache_affinity;
mod cache_stats;
mod cache_watch;
mod circuit;
mod congestion;
mod handlers;
mod prelude;
mod server;
mod state;
mod telegram;
mod telemetry;
mod tier;

use rdr_gateway::{load_credentials, load_embedded_model};
use std::{net::SocketAddr, sync::Arc};
use tracing::{error, info};

fn print_help() {
    println!("Laya Unified Rust Gateway & Dynamic Gatekeeper\n");
    println!("Usage: rdr-proxy [OPTIONS]\n");
    println!("Options:");
    println!("  -h, --help    Print this help menu and exit\n");
    println!("Environment Variables:");
    println!("  LAYA_PROXY_PORT         Port to listen on (default: 4000)");
    println!("  LAYA_SERVER_URL         Fallback external routing daemon");
    println!("  LAYA_TIER_DEVICE        auto (default), cpu, or cuda");
    println!("  LAYA_TIER_THREADS       CPU intra-op threads (default: 6)");
    println!("  LAYA_TIER_STATE_TOKENS  Prompt head tokens for tiering (default: 128)");
    println!("  LAYA_TIER_STATE_TAIL    Prompt tail tokens for tiering (default: 32)");
    println!("  LAYA_TIER_MODE          rules (default: no GPU, 0 VRAM), shadow (classifier routes, rules logged), or model");
    println!("  LAYA_RULES_FILE         Tier rules TOML (default ~/.config/laya/rules.toml; built-in rules if absent)");
    println!("  LAYA_PROVIDERS_FILE     Provider switches TOML (default ~/.config/laya/providers.toml; all enabled if absent)");
    println!("  LAYA_TIER_BATCH         0 runs the two classifier rubrics one at a time (default: batched)");
    println!("  LAYA_MODEL_FILE         Tier model file override (default: fp16 on CUDA)");
    println!("  LAYA_TOOL_FILTER        Tool filter mode: off | shadow (default) | on");
    println!("  LAYA_CACHE_KEEPALIVE    Prompt-cache keepalive: off | ask (default) | auto");
    println!("  LAYA_CACHE_KEEPALIVE_MAX  Keepalives per idle stretch (default: 3)");
    println!("  LAYA_CACHE_WARN_SECS    Warn this long before a cache expires (default: 90)");
    println!("  LAYA_CACHE_PING_SECS    Send keepalives this long before expiry (default: 20)");
    println!("  LAYA_CACHE_MIN_TOKENS   Ignore cached prefixes smaller than this (default: 20000)");
    println!("  LAYA_CACHE_AFFINITY     0 lets auto routing switch models mid-task (default: 1, keep warm caches)");
    println!("  LAYA_CACHE_AFFINITY_MIN_TOKENS  Prompts below this route freely (default: 8000)");
    println!("  LAYA_CACHE_AFFINITY_SECS  Presumed cache life when a provider states no TTL (default: 600)");
    println!("  LAYA_TELEGRAM_BOT_TOKEN / LAYA_TELEGRAM_CHAT_ID  Cache warnings with keepalive buttons\n");
    println!("Description:");
    println!("  High-performance universal proxy supporting OpenAI /v1/chat/completions and Anthropic /v1/messages.");
    println!("  Routes requests across 4 tiers (free, normal, brain, heavy) using an embedded");
    println!("  ModernBERT ONNX model (CPU, or ~1.7 GB VRAM with CUDA) with automatic fallback.");
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "-h" || a == "--help" || a == "help") {
        print_help();
        return;
    }

    tracing_subscriber::fmt::init();

    let port: u16 = std::env::var("LAYA_PROXY_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(4000);

    let credentials = Arc::new(load_credentials());
    info!("Loaded {} credentials from vault & environment", credentials.len());

    let tier_mode = tier::mode();
    // Rules mode never classifies, so the model and its ~1.7 GB of VRAM stay unloaded.
    let embedded_model = if tier_mode == tier::TierMode::Rules { None } else { load_embedded_model() };
    info!(
        "tier: mode {:?}, classifier {}",
        tier_mode,
        embedded_model.as_ref().map(|m| format!("{:?}", m.device)).unwrap_or_else(|| "not loaded".into())
    );
    if embedded_model.is_none() && tier_mode != tier::TierMode::Rules {
        let requested = std::env::var("LAYA_TIER_DEVICE").unwrap_or_default();
        if matches!(requested.to_ascii_lowercase().as_str(), "cuda" | "gpu") {
            error!("LAYA_TIER_DEVICE={requested}, but the tier model could not be loaded");
            std::process::exit(1);
        }
    }
    let state = state::AppState::new(credentials, embedded_model);
    let w = &state.cache_watch;
    info!(
        "prompt cache: affinity {} (min {} tokens, {}s window), keepalive {:?}",
        if w.affinity { "on" } else { "off" },
        w.affinity_min_tokens,
        w.affinity_window.as_secs(),
        w.policy,
    );
    cache_watch::spawn(state.clone());
    let app = server::router(state);

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    info!("Laya Unified Rust Gateway listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

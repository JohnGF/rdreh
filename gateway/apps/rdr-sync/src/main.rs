use rdr_gateway::load_credentials;
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    time::Duration,
};

const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";

#[derive(Parser, Debug)]
#[command(name = "rdr-sync", about = "Laya Model Awareness Sync & OpenRouter Promo Scanner")]
struct Args {
    #[arg(short, long, help = "Auto-configure optimal routing across 5 tiers based on active promotions, free endpoints, and BYOK keys")]
    auto: bool,

    #[arg(short = 'l', long, help = "Show recent OpenCode / Aider calls and routing decisions")]
    history: bool,

    #[arg(long, help = "Output raw parsed catalog as JSON")]
    json: bool,

    #[arg(short, long, help = "Search models by keyword (e.g. mistral, deepseek, qwen)")]
    search: Option<String>,

    #[arg(long, help = "Set active heavy brain tier model slug (e.g. anthropic/claude-sonnet-4.5)")]
    set_heavy: Option<String>,

    #[arg(long, help = "Set active brain / reasoning tier model slug (e.g. deepseek/deepseek-r1)")]
    set_brain: Option<String>,

    #[arg(long, help = "Set active normal workhorse model slug (e.g. deepseek/deepseek-chat)")]
    set_normal: Option<String>,

    #[arg(long, help = "Select workhorse engine ('gemini' [burn student grant], 'deepseek' [wholesale cash], or 'auto' [smart heuristic])")]
    workhorse: Option<String>,

    #[arg(long, help = "Set active free cloud model slug")]
    set_free: Option<String>,

    #[arg(long, help = "Auto-route normal tier to best active free OpenRouter endpoint")]
    prefer_free: bool,

    #[arg(long, help = "Reset active routing overrides back to defaults")]
    reset: bool,

    #[arg(short, long, help = "Sync silently without printing dashboard")]
    quiet: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct ModelEntry {
    id: String,
    name: String,
    context_length: usize,
    prompt_price_1m: f64,
    completion_price_1m: f64,
    is_free: bool,
    #[serde(default)]
    supports_tools: bool,
}
fn get_catalog_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/share/laya/models_catalog.json")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("Laya-Sync-RS/3.0.0")
        .build()?;

    // 1. Check history
    if args.history {
        match client.get("http://127.0.0.1:4000/history?limit=15").send().await {
            Ok(resp) => {
                if let Ok(val) = resp.json::<Value>().await {
                    let calls = val.get("recent_calls").and_then(|c| c.as_array());
                    if let Some(calls) = calls {
                        if calls.is_empty() {
                            println!("\x1b[1;33mNo recent turns recorded yet.\x1b[0m");
                            return Ok(());
                        }
                        println!("\n\x1b[1;36m=========================================================================================================\x1b[0m");
                        println!("\x1b[1;36m  ⚡ RECENT LAYA ROUTING DECISIONS (Last {} Calls)\x1b[0m", calls.len());
                        println!("\x1b[1;36m=========================================================================================================\x1b[0m\n");
                        println!("  {:<9} | {:<14} | {:<8} | {:<28} | {:<12} | {:<7} | Prompt Snippet", "Time", "Trace ID", "Tier", "Dispatched Model", "Context", "Latency");
                        println!("  {}", "-".repeat(105));
                        for c in calls {
                            let t_str = c.get("time_str").and_then(|t| t.as_str()).unwrap_or("");
                            let trace = c.get("trace_id").and_then(|t| t.as_str()).unwrap_or("-");
                            let tier = c.get("chosen_tier").and_then(|t| t.as_str()).unwrap_or("").to_uppercase();
                            let model = c.get("dispatched_model").and_then(|m| m.as_str()).unwrap_or("");
                            let ctx_raw = c.get("context_chars").and_then(|k| k.as_u64()).unwrap_or(0);
                            let chars = format!("{}k", ctx_raw / 1000);
                            let lat_raw = c.get("latency_ms").and_then(|l| l.as_u64()).unwrap_or(0);
                            let lat_str = if lat_raw > 0 { format!("{}ms", lat_raw) } else { "-".into() };
                            let snip = c.get("prompt_snippet").and_then(|s| s.as_str()).unwrap_or("").replace('\n', " ");
                            let snip_short = rdr_gateway::routing::safe_head(&snip, 30);
                            println!("  {:<9} | \x1b[90m{:<14}\x1b[0m | \x1b[1;32m{:<8}\x1b[0m | {:<28} | {:<12} | {:<7} | {}", t_str, trace, tier, model, chars, lat_str, snip_short);
                        }
                        println!();
                        return Ok(());
                    }
                }
            }
            Err(e) => {
                println!("\x1b[1;31m[!] Error fetching call history from proxy:\x1b[0m {}", e);
                return Ok(());
            }
        }
    }

    // 2. Fetch OpenRouter catalog
    let resp = client.get(OPENROUTER_MODELS_URL).send().await?;
    let json_data: Value = resp.json().await?;
    let raw_models = json_data.get("data").and_then(|d| d.as_array()).cloned().unwrap_or_default();

    let mut free_list = Vec::new();
    let mut coding_workhorses = Vec::new();
    let mut frontier_reasoning = Vec::new();

    for m in &raw_models {
        let id = m.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string();
        let name = m.get("name").and_then(|n| n.as_str()).unwrap_or(&id).to_string();
        let ctx = m.get("context_length").and_then(|c| c.as_u64()).unwrap_or(0) as usize;
        let pricing = m.get("pricing");
        let p_in = pricing.and_then(|p| p.get("prompt")).and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) * 1_000_000.0;
        let p_out = pricing.and_then(|p| p.get("completion")).and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) * 1_000_000.0;

        let is_free = (p_in == 0.0 && p_out == 0.0) || id.contains(":free");
        let supports_tools = m
            .get("supported_parameters")
            .and_then(|p| p.as_array())
            .is_some_and(|p| p.iter().any(|v| v.as_str() == Some("tools")));
        let entry = ModelEntry {
            id: id.clone(),
            name,
            context_length: ctx,
            prompt_price_1m: (p_in * 10000.0).round() / 10000.0,
            completion_price_1m: (p_out * 10000.0).round() / 10000.0,
            is_free,
            supports_tools,
        };

        let is_non_chat = !is_text_chat(m);
        if is_router_or_alias(&id, pricing) {
            continue;
        }

        if is_free && !is_non_chat {
            free_list.push(entry.clone());
        }
        if !is_free && !is_non_chat && p_in <= 0.80 && ctx >= 32_000 {
            let lower = id.to_lowercase();
            if lower.contains("code") || lower.contains("coder") || lower.contains("deepseek") || lower.contains("qwen") || lower.contains("flash") {
                coding_workhorses.push(entry.clone());
            }
        }
        if !is_non_chat && supports_tools && (id.contains("r1") || id.contains("reasoner") || id.contains("o1") || id.contains("o3") || id.contains("sonnet") || id.contains("pro")) {
            if ctx >= 64_000 {
                frontier_reasoning.push(entry);
            }
        }
    }

    // Tool-capable first (agent turns need them), then by context window.
    free_list.sort_by(|a, b| b.supports_tools.cmp(&a.supports_tools).then(b.context_length.cmp(&a.context_length)));
    coding_workhorses.sort_by(|a, b| a.prompt_price_1m.partial_cmp(&b.prompt_price_1m).unwrap());
    frontier_reasoning.sort_by(|a, b| a.prompt_price_1m.partial_cmp(&b.prompt_price_1m).unwrap());

    // Search query
    if let Some(ref q) = args.search {
        let q_lower = q.to_lowercase();
        let matches: Vec<&Value> = raw_models.iter().filter(|m| {
            m.get("id").and_then(|i| i.as_str()).map(|s| s.to_lowercase().contains(&q_lower)).unwrap_or(false)
        }).collect();

        println!("\n\x1b[1;36mFound {} models matching '{}':\x1b[0m\n", matches.len(), q);
        println!("  {:<46} | {:<10} | {:<8} | {:<8}", "Model ID", "Context", "In / 1M", "Out / 1M");
        println!("  {}", "-".repeat(78));
        for m in matches.iter().take(20) {
            let id = m.get("id").and_then(|i| i.as_str()).unwrap_or("");
            let ctx = format!("{}k", m.get("context_length").and_then(|c| c.as_u64()).unwrap_or(0) / 1024);
            let p_in = m.get("pricing").and_then(|p| p.get("prompt")).and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) * 1_000_000.0;
            let p_out = m.get("pricing").and_then(|p| p.get("completion")).and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) * 1_000_000.0;
            println!("  \x1b[1m{:<46}\x1b[0m | {:<10} | ${:<7.2} | ${:<7.2}", id, ctx, p_in, p_out);
        }
        println!();
        return Ok(());
    }

    // Load active routing from disk
    let catalog_path = get_catalog_path();
    let mut active_routing: HashMap<String, String> = HashMap::new();
    if catalog_path.exists() {
        if let Ok(content) = fs::read_to_string(&catalog_path) {
            if let Ok(val) = serde_json::from_str::<Value>(&content) {
                if let Some(obj) = val.get("active_routing").and_then(|r| r.as_object()) {
                    for (k, v) in obj {
                        if let Some(s) = v.as_str() {
                            active_routing.insert(k.clone(), s.to_string());
                        }
                    }
                }
            }
        }
    }

    if args.reset {
        active_routing.clear();
        println!("\x1b[1;32m[✓]\x1b[0m Reset active routing to defaults.");
    }
    if args.auto {
        active_routing.insert("heavy".into(), "anthropic/claude-sonnet-4.5".into());
        if let Some(first_free) = free_list.first() {
            active_routing.insert("free".into(), first_free.id.clone());
        }
        let creds = load_credentials();
        if creds.contains_key("DEEPSEEK_API_KEY") {
            active_routing.remove("brain");
            active_routing.remove("normal");
        } else {
            active_routing.insert("brain".into(), "deepseek/deepseek-r1".into());
            if let Some(first_wh) = coding_workhorses.first() {
                active_routing.insert("normal".into(), first_wh.id.clone());
            }
        }
        println!("\x1b[1;32m[✓]\x1b[0m \x1b[1mAuto Mode Activated:\x1b[0m 5-tier routing optimized for lowest cost, BYOK direct zero-tax, and top frontier intelligence.");
    }

    if let Some(heavy) = args.set_heavy {
        active_routing.insert("heavy".into(), heavy.trim().into());
        active_routing.insert("pro".into(), heavy.trim().into());
        println!("\x1b[1;32m[✓]\x1b[0m Updated heavy architect tier -> \x1b[1m{}\x1b[0m", heavy.trim());
    }
    if let Some(brain) = args.set_brain {
        active_routing.insert("brain".into(), brain.trim().into());
        active_routing.insert("thinking".into(), brain.trim().into());
        println!("\x1b[1;32m[✓]\x1b[0m Updated brain reasoning tier -> \x1b[1m{}\x1b[0m", brain.trim());
    }
    if let Some(normal) = args.set_normal {
        active_routing.insert("normal".into(), normal.trim().into());
        active_routing.insert("flash".into(), normal.trim().into());
        println!("\x1b[1;32m[✓]\x1b[0m Updated normal workhorse tier -> \x1b[1m{}\x1b[0m", normal.trim());
    }
    if let Some(wh) = args.workhorse {
        let clean = wh.to_lowercase();
        match clean.as_str() {
            "free" | "gemini-free" => {
                active_routing.insert("workhorse".into(), "free".into());
                active_routing.insert("normal".into(), "gemini-3.5-flash".into());
                println!("\x1b[1;32m[✓]\x1b[0m Workhorse locked to: \x1b[1;32mGoogle Gemini 3.5 Flash Free ($0.00 - 10,000 RPD / 1M Context)\x1b[0m");
            }
            "groq" => {
                active_routing.insert("workhorse".into(), "groq".into());
                active_routing.insert("normal".into(), "openai/gpt-oss-120b".into());
                println!("\x1b[1;32m[✓]\x1b[0m Workhorse locked to: \x1b[1;32mGroq Cloud Free ($0.00 LPU)\x1b[0m");
            }
            "gemini" | "google" => {
                active_routing.insert("workhorse".into(), "gemini".into());
                println!("\x1b[1;32m[✓]\x1b[0m Workhorse locked to: \x1b[1;34mGoogle Gemini 3.8 Flash (Student Grant Burner)\x1b[0m");
            }
            "deepseek" | "ds" => {
                active_routing.insert("workhorse".into(), "deepseek".into());
                println!("\x1b[1;32m[✓]\x1b[0m Workhorse locked to: \x1b[1;32mDeepSeek V3 Wholesale ($0.27/M)\x1b[0m");
            }
            "auto" => {
                active_routing.remove("workhorse");
                active_routing.remove("normal");
                println!("\x1b[1;32m[✓]\x1b[0m Workhorse set to: \x1b[1;36mAuto Heuristic (Diffs -> DeepSeek V3, Scaffold/Wide -> Gemini Grant / Free)\x1b[0m");
            }
            other => {
                println!("\x1b[1;31m[!] Unknown workhorse preference '{}'. Valid options: 'free', 'groq', 'gemini', 'deepseek', 'auto'\x1b[0m", other);
            }
        }
    }
    if let Some(free_slug) = args.set_free {
        active_routing.insert("free".into(), free_slug.trim().into());
        println!("\x1b[1;32m[✓]\x1b[0m Updated free cloud tier -> \x1b[1m{}\x1b[0m", free_slug.trim());
    }
    if args.prefer_free {
        let creds = load_credentials();
        if creds.contains_key("GEMINI_API_KEY") {
            active_routing.insert("normal".into(), "gemini-3.5-flash".into());
            active_routing.insert("free".into(), "gemini-3.5-flash".into());
            println!("\x1b[1;32m[✓]\x1b[0m Prefer-free active! Routed normal & free tiers to \x1b[1mGoogle Gemini 3.5 Flash ($0.00 Free Tier - 10k RPD / 1M Ctx)\x1b[0m");
        } else if creds.contains_key("GROQ_API_KEY") {
            active_routing.insert("normal".into(), "openai/gpt-oss-120b".into());
            active_routing.insert("free".into(), "openai/gpt-oss-120b".into());
            println!("\x1b[1;32m[✓]\x1b[0m Prefer-free active! Routed normal & free tiers to \x1b[1mGroq Free (openai/gpt-oss-120b)\x1b[0m");
        } else if let Some(first_free) = free_list.first() {
            active_routing.insert("normal".into(), first_free.id.clone());
            active_routing.insert("free".into(), first_free.id.clone());
            println!("\x1b[1;32m[✓]\x1b[0m Prefer-free active! Routed normal & free tiers to \x1b[1m{}\x1b[0m", first_free.id);
        }
    }

    let creds = load_credentials();

    // Query live OpenRouter balance telemetry
    let mut or_balance_info = None;
    if let Some(key) = creds.get("OPENROUTER_API_KEY") {
        if let Ok(resp) = client.get("https://openrouter.ai/api/v1/auth/key")
            .header("Authorization", format!("Bearer {}", key))
            .send()
            .await
        {
            if let Ok(val) = resp.json::<Value>().await {
                if let Some(data) = val.get("data") {
                    let usage = data.get("usage").and_then(|u| u.as_f64()).unwrap_or(0.0);
                    let limit = data.get("limit").and_then(|l| l.as_f64());
                    let limit_rem = data.get("limit_remaining").and_then(|l| l.as_f64());
                    or_balance_info = Some((usage, limit, limit_rem));
                }
            }
        }
    }

    let catalog = json!({
        "updated_at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        "total_models": raw_models.len(),
        "free_models": free_list,
        "coding_workhorses": coding_workhorses.iter().take(15).collect::<Vec<_>>(),
        "frontier_reasoning": frontier_reasoning.iter().take(15).collect::<Vec<_>>(),
        "active_routing": active_routing,
    });

    if let Some(parent) = catalog_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&catalog_path, serde_json::to_string_pretty(&catalog)?)?;
    write_discovered_pool(&free_list);

    // Keep OpenCode configuration synced with active tiers and BYOK models
    update_opencode_config();

    if args.json {
        println!("{}", serde_json::to_string_pretty(&catalog)?);
        return Ok(());
    }

    if !args.quiet {
        println!("\n\x1b[1;36m========================================================================\x1b[0m");
        println!("\x1b[1;36m  ⚡ LAYA MARKET AWARENESS DASHBOARD \x1b[0m (\x1b[1;32m{} Models Scanned\x1b[0m)", raw_models.len());
        println!("\x1b[1;36m========================================================================\x1b[0m\n");

        println!("\x1b[1;33m🎓 ACTIVE WALLETS & GRANT STRATEGY:\x1b[0m");
        println!("  • \x1b[1;32m[Student Grant Active]\x1b[0m Google AI Studio: $60.00 Grant (Expires Jul 2027) -> Priority #1 Workhorse");
        if creds.contains_key("DEEPSEEK_API_KEY") {
            println!("  • \x1b[1;32m[Wholesale Cash]\x1b[0m DeepSeek Direct: ~€3.00 Cash Balance -> Precision Diffs & Deep Logic (R1)");
        }
        if let Some((usage, _limit, limit_rem)) = or_balance_info {
            let rem_str = limit_rem.map(|r| format!("${:.2} remaining", r)).unwrap_or_else(|| "active".into());
            println!("  • \x1b[1;32m[OpenRouter Live Telemetry]\x1b[0m Usage: ${:.2} ({}) -> SWE Architect Reserve", usage, rem_str);
        } else if creds.contains_key("OPENROUTER_API_KEY") {
            println!("  • \x1b[1;32m[OpenRouter Connected]\x1b[0m Frontier SWE Architect Reserve");
        }

        println!("\n\x1b[1;32m🟢 ACTIVE FREE ENDPOINTS ($0.00 / token)\x1b[0m");
        println!("  {:<46} | {:<10} | {:<8} | {:<8}", "Model ID", "Context", "Input", "Output");
        println!("  {}", "-".repeat(78));
        for m in free_list.iter().take(6) {
            println!("  \x1b[1m{:<46}\x1b[0m | {:<10} | $0.00    | $0.00", m.id, format!("{}k", m.context_length / 1024));
        }

        println!("\n\x1b[1;34m🔵 VALUE-FOR-MONEY CODING WORKHORSES (< $0.80 / 1M tokens)\x1b[0m");
        println!("  {:<46} | {:<10} | {:<8} | {:<8}", "Model ID", "Context", "In / 1M", "Out / 1M");
        println!("  {}", "-".repeat(78));
        for m in coding_workhorses.iter().take(6) {
            println!("  \x1b[1m{:<46}\x1b[0m | {:<10} | ${:<7.2} | ${:<7.2}", m.id, format!("{}k", m.context_length / 1024), m.prompt_price_1m, m.completion_price_1m);
        }

        let wh_mode = active_routing.get("workhorse").map(|s| s.as_str()).unwrap_or("auto");
        let wh_label = match wh_mode {
            "gemini" => "Google Gemini 3.8 Flash (Student Grant Burner)",
            "deepseek" => "DeepSeek V3 (Direct Wholesale - $0.27/M)",
            _ => "Auto Dual-Engine (Gemini Grant for scaffold/wide context, DeepSeek for surgical diffs)",
        };

        println!("\n\x1b[1;33m🎯 ACTIVE LAYA 4-TIER GATEKEEPER ROUTING (0 VRAM):\x1b[0m");
        let act_free = active_routing.get("free").cloned().unwrap_or_else(|| "Groq Llama 3.3 70B / OpenRouter Free ($0.00)".into());
        let act_brain = active_routing.get("brain").cloned().unwrap_or_else(|| {
            if creds.contains_key("DEEPSEEK_API_KEY") { "DeepSeek R1 (Direct Wholesale - $0.55/M)".into() } else { "deepseek/deepseek-r1".into() }
        });
        let act_heavy = active_routing.get("heavy").cloned().unwrap_or_else(|| "Claude Sonnet 4.5 (anthropic/claude-sonnet-4.5)".into());

        println!("  • \x1b[1;36m1. Free Model         (Zero-Cost Cloud)\x1b[0m : {}", act_free);
        println!("  • \x1b[1;34m2. Normal Workhorse   (Dual-Engine)\x1b[0m     : \x1b[1;32m{}\x1b[0m", wh_label);
        println!("  • \x1b[1;35m3. Brain Model        (Deep Logic / R1)\x1b[0m : {}", act_brain);
        println!("  • \x1b[1;31m4. Heavy Brain Model  (Architecture/SWE)\x1b[0m : {}", act_heavy);

        println!("\n\x1b[1;32m[✓]\x1b[0m Catalog snapshot saved to {}", catalog_path.display());
    }

    Ok(())
}

/// Text in, text only out, interactive: the only models a chat tier can use.
/// Media generators also emit text (Lyria: text+audio), so output must be
/// text alone. `:batch` slugs are batch-API only. Falls back to a name check
/// when OpenRouter omits the architecture block.
fn is_text_chat(m: &Value) -> bool {
    let id = m.get("id").and_then(|i| i.as_str()).unwrap_or("").to_lowercase();
    if id.ends_with(":batch") {
        return false;
    }
    let modalities = |key: &str| {
        m.pointer(&format!("/architecture/{key}"))
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>())
    };
    if let (Some(input), Some(output)) = (modalities("input_modalities"), modalities("output_modalities")) {
        return input.contains(&"text") && output == ["text"];
    }
    !["whisper", "audio", "lyria", "embed", "music"].iter().any(|w| id.contains(w))
}

/// Routers pick a model per request (OpenRouter prices them `-1`, "variable",
/// and names its own `openrouter/…`); `~…-latest` slugs alias a concrete model
/// that is already listed. Neither belongs in a price or capability ranking.
fn is_router_or_alias(id: &str, pricing: Option<&Value>) -> bool {
    let variable = |k: &str| {
        pricing
            .and_then(|p| p.get(k))
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .is_some_and(|p| p < 0.0)
    };
    id.starts_with("openrouter/") || id.starts_with('~') || variable("prompt") || variable("completion")
}

/// Most discovered models the free pool should try before falling through.
const MAX_DISCOVERED: usize = 8;

/// Free-pool entries for tool-capable OpenRouter `:free` chat models (see
/// `rdr_gateway::routing::free_pool`). Hand-ranked ids in models.toml win.
fn discovered_pool_toml(free_list: &[ModelEntry]) -> String {
    use rdr_gateway::routing::free_pool::DISCOVERED_QUALITY;
    let mut out = String::from(
        "# Written by rdr-sync from OpenRouter's catalog; do not edit.\n\
         # Override or rank an entry by listing its id in ~/.config/laya/models.toml.\n",
    );
    let picks = free_list.iter().filter(|m| m.id.ends_with(":free") && m.supports_tools).take(MAX_DISCOVERED);
    for m in picks {
        out.push_str(&format!(
            "\n[[model]]\nid = \"{}\"\ntools = true\ncontext = {}\nquality = {}\n",
            m.id, m.context_length, DISCOVERED_QUALITY
        ));
    }
    out
}

fn write_discovered_pool(free_list: &[ModelEntry]) {
    let Some(path) = rdr_gateway::routing::free_pool::discovered_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::write(&path, discovered_pool_toml(free_list)) {
        eprintln!("[!] could not write {}: {e}", path.display());
    }
}

/// Model-list entries rdr-sync used to write that duplicate a tier; removed on sync.
const LEGACY_PINS: &[&str] = &["gemini-3.8-flash", "deepseek-chat", "deepseek-reasoner", "openrouter/free"];

/// The picker entries laya owns, labelled by purpose rather than by model so
/// the labels stay true when routing changes. The dispatched model is in each
/// response's `x-rdr-dispatched-model` header.
fn managed_opencode_models() -> Value {
    json!({
        "auto": { "name": "⚡ Auto: laya picks the tier" },
        "free": { "name": "🟢 Free: quick questions and small edits" },
        "normal": { "name": "🔵 Normal: everyday coding" },
        "brain": { "name": "🟣 Brain: hard reasoning and debugging" },
        "heavy": { "name": "🔴 Heavy: architecture and large refactors" },
        "iaedu": { "name": "🎓 IAedu: chat only, no tools" },
    })
}

/// Rewrites laya's managed entries in opencode.json, keeps any entry the user
/// added, and drops the legacy pins and the old `OpenRouter: <heavy>` entry.
fn sync_opencode_models(existing: Option<&Value>) -> Value {
    let mut models = existing.and_then(|m| m.as_object()).cloned().unwrap_or_default();
    models.retain(|id, entry| {
        let legacy_heavy = entry.get("name").and_then(|n| n.as_str()).is_some_and(|n| n.starts_with("OpenRouter: "));
        !LEGACY_PINS.contains(&id.as_str()) && !legacy_heavy
    });
    if let Some(managed) = managed_opencode_models().as_object() {
        for (id, entry) in managed {
            models.insert(id.clone(), entry.clone());
        }
    }
    Value::Object(models)
}

fn update_opencode_config() {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let opencode_path = PathBuf::from(home).join(".config/opencode/opencode.json");
    let Ok(content) = fs::read_to_string(&opencode_path) else { return };
    let Ok(mut val) = serde_json::from_str::<Value>(&content) else { return };
    let Some(rdr_provider) = val.pointer_mut("/provider/laya") else { return };
    rdr_provider["models"] = sync_opencode_models(rdr_provider.get("models"));
    if let Ok(pretty) = serde_json::to_string_pretty(&val) {
        let _ = fs::write(&opencode_path, pretty + "\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, tools: bool, ctx: usize) -> ModelEntry {
        ModelEntry {
            id: id.into(),
            name: id.into(),
            context_length: ctx,
            prompt_price_1m: 0.0,
            completion_price_1m: 0.0,
            is_free: true,
            supports_tools: tools,
        }
    }

    #[test]
    fn text_chat_uses_modalities_before_names() {
        let music = json!({ "id": "google/lyria-3-pro-preview", "architecture": { "input_modalities": ["text"], "output_modalities": ["audio"] } });
        let inkling = json!({ "id": "thinkingmachines/inkling:free", "architecture": { "input_modalities": ["text"], "output_modalities": ["text"] } });
        assert!(!is_text_chat(&music));
        assert!(is_text_chat(&inkling));
        assert!(!is_text_chat(&json!({ "id": "openai/whisper-large" })));
        let lyria = json!({ "id": "google/lyria-3-pro-preview", "architecture": { "input_modalities": ["text", "image"], "output_modalities": ["text", "audio"] } });
        assert!(!is_text_chat(&lyria));
        let batch = json!({ "id": "openai/gpt-6-luna-pro:batch", "architecture": { "input_modalities": ["text"], "output_modalities": ["text"] } });
        assert!(!is_text_chat(&batch));
    }

    #[test]
    fn routers_and_aliases_are_not_ranked() {
        let variable = json!({ "prompt": "-1", "completion": "-1" });
        let priced = json!({ "prompt": "0.0000008", "completion": "0.0000032" });
        assert!(is_router_or_alias("openrouter/pareto-code", Some(&variable)));
        assert!(is_router_or_alias("nvidia/switchyard", Some(&variable)));
        assert!(is_router_or_alias("openrouter/free", Some(&json!({ "prompt": "0", "completion": "0" }))));
        assert!(is_router_or_alias("~deepseek/deepseek-flash-latest", Some(&priced)));
        assert!(!is_router_or_alias("deepseek/deepseek-v4.1-flash", Some(&priced)));
    }

    #[test]
    fn discovered_pool_keeps_only_free_tool_models() {
        let list = [entry("a/x:free", true, 1000), entry("b/y:free", false, 2000), entry("c/z", true, 3000)];
        let toml_text = discovered_pool_toml(&list);
        let pool = rdr_gateway::routing::free_pool::parse_pool(&toml_text).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].id, "a/x:free");
        assert_eq!(pool[0].quality, rdr_gateway::routing::free_pool::DISCOVERED_QUALITY);
    }

    #[test]
    fn opencode_sync_keeps_user_entries_and_drops_legacy_pins() {
        let existing = json!({
            "free": { "name": "🟢 Free Tier (gemini-3.5-flash)" },
            "deepseek-chat": { "name": "DeepSeek V3 Direct Wholesale ($0.27/M)" },
            "anthropic/claude-sonnet-4.5": { "name": "OpenRouter: anthropic/claude-sonnet-4.5" },
            "my/pinned-model": { "name": "mine" },
        });
        let synced = sync_opencode_models(Some(&existing));
        let ids: Vec<&String> = synced.as_object().unwrap().keys().collect();
        assert!(ids.contains(&&"my/pinned-model".to_string()));
        assert!(!ids.contains(&&"deepseek-chat".to_string()));
        assert!(!ids.contains(&&"anthropic/claude-sonnet-4.5".to_string()));
        assert_eq!(synced["free"]["name"], "🟢 Free: quick questions and small edits");
        assert_eq!(ids.len(), 7);
    }
}

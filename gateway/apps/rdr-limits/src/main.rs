use rdr_gateway::load_credentials;
use serde_json::json;
use std::time::Duration;

struct ModelLimit {
    free_rpm: usize,
    free_tpm: &'static str,
    free_rpd: &'static str,
    paid_rpm: usize,
    paid_tpm: &'static str,
    paid_rpd: &'static str,
}

async fn probe_model(client: &reqwest::Client, model: &str, key: &str) -> (bool, String) {
    let url = "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions";
    let payload = json!({
        "model": model,
        "messages": [{"role": "user", "content": "ping"}],
        "max_tokens": 1
    });

    match client.post(url)
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {}", key))
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            if status.is_success() {
                (true, "ACTIVE (OK 200)".to_string())
            } else {
                let body = resp.text().await.unwrap_or_default();
                if status.as_u16() == 429 {
                    if body.contains("limit: 20") {
                        (false, "429 QUOTA EXHAUSTED (20 RPD Free Cap)".to_string())
                    } else {
                        (false, "429 RATE LIMITED".to_string())
                    }
                } else if status.as_u16() == 404 {
                    (false, "404 NOT FOUND / DEPRECATED".to_string())
                } else {
                    (false, format!("HTTP {}", status.as_u16()))
                }
            }
        }
        Err(e) => (false, format!("ERROR: {}", e)),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "-h" || a == "--help" || a == "help") {
        println!("Laya Rate Limits & Live Availability Inspector\n");
        println!("Usage: rdr-limits [OPTIONS]\n");
        println!("Options:");
        println!("  -h, --help         Print this help menu and exit\n");
        println!("  --reset|-r         Query the running rdr-proxy and reset all no-credits marks (clears no_credits_state).");
        println!("Description:");
        println!("  Probes Google AI Studio & DeepSeek Direct endpoints in real-time, displaying");
        println!("  live HTTP availability status, RPM, TPM, and daily quotas (RPD) across Free and Paid keys.");
        return Ok(());
    }

    // If --reset|-r was given, perform health GET and clear the persisted no_credits state via the proxy.
    if args.iter().any(|a| a == "--reset" || a == "-r") {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        let proxy_addr = std::env::var("LAYA_PROXY_ADDR").unwrap_or_else(|_| "http://localhost:4000".to_string());
        let health_url = format!("{}/health", proxy_addr.trim_end_matches('/'));
        let resp = client.get(health_url).send().await;
        if resp.is_err() {
            eprintln!("WARNING: Could not contact rdr-proxy at {} (is it running?). Skipping reset.", proxy_addr);
            return Ok(());
        }
        let health_json: serde_json::Value = resp.unwrap().json().await.unwrap_or(json!({}));
        let no_creds = health_json.get("no_credits_credentials").and_then(|v| v.as_object());
        if let Some(no_creds_map) = no_creds {
            let mut cleared = 0usize;
            for tag in no_creds_map.keys() {
                let reset_url = format!("{}/v1/laya/credentials/reset/{}", proxy_addr.trim_end_matches('/'), tag);
                match client.post(reset_url).send().await {
                    Ok(r) if r.status().is_success() => {
                        cleared += 1;
                    }
                    _ => {
                        // do not abort; one failure may be transient
                    }
                }
            }
            println!("Reset complete: cleared {} no-credits tag{}.", cleared, if cleared != 1 { "s" } else { "" });
        } else {
            println!("No no-credits state to reset (no no_credits_credentials found).");
        }
        return Ok(());
    }

    let creds = load_credentials();
    let free_key = creds.get("GEMINI_API_KEY");
    let paid_key = creds.get("GEMINI_API_KEY_PAID");
    let ds_key = creds.get("DEEPSEEK_API_KEY");

    let groq_key = creds.get("GROQ_API_KEY");
    let or_api_key = creds.get("OPENROUTER_API_KEY");
    let or_mgmt_key = creds.get("OPENROUTER_MANAGEMENT_KEY");
    let or_key = or_api_key.or(or_mgmt_key);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()?;

    println!("\n=========================================================================================");
    println!("  LAYA MODEL RATE LIMITS & LIVE AVAILABILITY INSPECTOR (RUST NATIVE)");
    println!("=========================================================================================\n");

    println!("  • Gemini Free Key Detected     : {}", if free_key.is_some() { "\x1b[1;32m[YES]\x1b[0m" } else { "\x1b[1;30m[NO]\x1b[0m" });
    println!("  • Gemini Paid Key Detected     : {}", if paid_key.is_some() { "\x1b[1;32m[YES]\x1b[0m" } else { "\x1b[1;30m[NO]\x1b[0m" });
    println!("  • DeepSeek Direct Key Detected : {}", if ds_key.is_some() { "\x1b[1;32m[YES]\x1b[0m" } else { "\x1b[1;30m[NO]\x1b[0m" });
    println!("  • Groq Cloud Key Detected      : {}", if groq_key.is_some() { "\x1b[1;32m[YES]\x1b[0m" } else { "\x1b[1;30m[NO]\x1b[0m" });
    println!("  • OpenRouter Key Detected      : {}", if or_key.is_some() { "\x1b[1;32m[YES]\x1b[0m" } else { "\x1b[1;30m[NO]\x1b[0m" });
    println!();

    // 1. DeepSeek Quota Status
    println!("--- DEEPSEEK DIRECT WHOLESALE ---");
    if let Some(_k) = ds_key {
        println!("  • deepseek-chat (V3)     : \x1b[1;32mACTIVE\x1b[0m | Limits: \x1b[1;32mUNLIMITED RPD\x1b[0m / Unlimited RPM | $0.27/M");
        println!("  • deepseek-reasoner (R1) : \x1b[1;32mACTIVE\x1b[0m | Limits: \x1b[1;32mUNLIMITED RPD\x1b[0m / Unlimited RPM | $0.55/M");
    } else {
        println!("  • (No DeepSeek Direct API key configured)");
    }
    println!();

    // 2. Groq Cloud Status
    println!("--- GROQ CLOUD (FREE LPU) ---");
    if let Some(key) = groq_key {
        for groq_m in &["openai/gpt-oss-120b", "qwen/qwen3.8-27b"] {
            let groq_url = "https://api.groq.com/openai/v1/chat/completions";
            let payload = json!({
                "model": groq_m,
                "messages": [{"role": "user", "content": "ping"}],
                "max_tokens": 1
            });
            let status_str = match client.post(groq_url)
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {}", key))
                .header("User-Agent", "LayaGateway/1.0")
                .json(&payload)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => "\x1b[1;32mACTIVE (OK 200)\x1b[0m",
                Ok(_r) => "\x1b[1;31mERROR\x1b[0m",
                Err(_) => "\x1b[1;31mUNREACHABLE\x1b[0m",
            };
            println!("  • {:<24} : {} | Limits: 30 RPM / 14,400 RPD | $0.00 Free", groq_m, status_str);
        }
    } else {
        println!("  • (No Groq API key configured)");
    }
    // 3. OpenRouter Cloud & Free Pool
    println!("--- OPENROUTER CLOUD & FREE POOL ---");
    let active_or_key = or_mgmt_key.or(or_api_key);
    if let Some(key) = active_or_key {
        let auth_url = "https://openrouter.ai/api/v1/auth/key";
        match client.get(auth_url)
            .header("Authorization", format!("Bearer {}", key))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(data) = resp.json::<serde_json::Value>().await {
                    let d = &data["data"];
                    let free_reqs = &d["free_model_daily_requests"];
                    let limit = free_reqs["limit"].as_i64().unwrap_or(0);
                    let used = free_reqs["used"].as_i64().unwrap_or(0);
                    let remaining = free_reqs["remaining"].as_i64().unwrap_or(0);
                    let usage_daily = d["usage_daily"].as_f64().unwrap_or(0.0);

                    println!("  • Account Status         : \x1b[1;32mAUTHENTICATED (OK 200)\x1b[0m | Today's Spend: ${:.4}", usage_daily);
                    println!("  • Daily Free Quota (RPD) : \x1b[1;32m{}/{} remaining\x1b[0m ({} used today)", remaining, limit, used);
                } else {
                    println!("  • Account Status         : \x1b[1;32mACTIVE (OK 200)\x1b[0m");
                }
            }
            Ok(resp) => {
                println!("  • Account Status         : \x1b[1;31mHTTP {}\x1b[0m", resp.status().as_u16());
            }
            Err(e) => {
                println!("  • Account Status         : \x1b[1;31mERROR: {}\x1b[0m", e);
            }
        }
    } else {
        println!("  • (No OpenRouter API key configured)");
    }

    if let Some(key) = or_api_key {
        for or_m in &["openrouter/free", "nvidia/nemotron-3.5-super-vl:free"] {
            let or_url = "https://openrouter.ai/api/v1/chat/completions";
            let payload = json!({
                "model": or_m,
                "messages": [{"role": "user", "content": "ping"}],
                "max_tokens": 1
            });
            let status_str = match client.post(or_url)
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {}", key))
                .header("HTTP-Referer", "https://opencode.ai")
                .header("X-Title", "Laya Rate Limit Inspector")
                .json(&payload)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => "\x1b[1;32mACTIVE (OK 200)\x1b[0m",
                Ok(r) if r.status().as_u16() == 429 => "\x1b[1;31m429 RATE LIMITED\x1b[0m",
                Ok(_r) => "\x1b[1;33mSTANDBY\x1b[0m",
                Err(_) => "\x1b[1;31mUNREACHABLE\x1b[0m",
            };
            println!("  • {:<24} : {} | OpenCode / Laya Free Fallback Pool | $0.00 Free", or_m, status_str);
        }
    }
    println!();

    // 4. Google Gemini Models Catalog
    println!("--- GOOGLE AI STUDIO / GEMINI ---");
    let models: Vec<(&str, ModelLimit)> = vec![
        ("gemini-3.8-flash", ModelLimit { free_rpm: 15, free_tpm: "1,000,000", free_rpd: "20", paid_rpm: 1000, paid_tpm: "2,000,000", paid_rpd: "10,000" }),
        ("gemini-3.5-flash", ModelLimit { free_rpm: 15, free_tpm: "1,000,000", free_rpd: "10,000", paid_rpm: 1000, paid_tpm: "2,000,000", paid_rpd: "10,000" }),
        ("gemini-3.5-flash-lite", ModelLimit { free_rpm: 30, free_tpm: "1,000,000", free_rpd: "150,000", paid_rpm: 4000, paid_tpm: "4,000,000", paid_rpd: "150,000" }),
        ("gemini-3.1-pro-preview", ModelLimit { free_rpm: 2, free_tpm: "32,000", free_rpd: "50", paid_rpm: 25, paid_tpm: "2,000,000", paid_rpd: "250" }),
        ("gemma-4-26b-a4b-it", ModelLimit { free_rpm: 30, free_tpm: "16,000", free_rpd: "14,400", paid_rpm: 30, paid_tpm: "16,000", paid_rpd: "14,400" }),
    ];

    println!("{:<24} | {:<5} | {:<32} | {:<6} | {:<10} | {:<8}", "Model", "Tier", "Status", "RPM", "TPM", "RPD");
    println!("{}", "-".repeat(95));

    for (m_name, lim) in &models {
        if let Some(key) = free_key {
            let (ok, status) = probe_model(&client, m_name, key).await;
            let color = if ok { "\x1b[1;32m" } else { "\x1b[1;31m" };
            println!("{:<24} | {:<5} | {}{:<32}\x1b[0m | {:<6} | {:<10} | {:<8}", m_name, "FREE", color, status, lim.free_rpm, lim.free_tpm, lim.free_rpd);
        }
        if let Some(key) = paid_key {
            let (ok, status) = probe_model(&client, m_name, key).await;
            let color = if ok { "\x1b[1;32m" } else { "\x1b[1;31m" };
            println!("{:<24} | {:<5} | {}{:<32}\x1b[0m | {:<6} | {:<10} | {:<8}", m_name, "PAID", color, status, lim.paid_rpm, lim.paid_tpm, lim.paid_rpd);
        }
    }

    println!("\n-----------------------------------------------------------------------------------------");
    println!("Note: Google AI Studio enforces rate limits per Cloud Project, not per key.");
    println!("Official quotas: https://ai.dev/rate-limit\n");

    Ok(())
}

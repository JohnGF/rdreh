use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
};

pub fn load_credentials() -> HashMap<String, String> {
    let mut creds = HashMap::new();

    // 1. In-Memory RAM-disk credentials (/run/user/<uid>/credentials/api_keys.env)
    let ramdisk_path = std::env::var("XDG_RUNTIME_DIR")
        .map(|p| PathBuf::from(p).join("credentials/api_keys.env"))
        .unwrap_or_else(|_| PathBuf::from("/run/user/1000/credentials/api_keys.env"));
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let vault_path = PathBuf::from(&home).join(".config/credentials/api_keys.env");

    for p in &[ramdisk_path, vault_path] {
        if let Ok(content) = fs::read_to_string(p) {
            for line in content.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                if line.starts_with("set -gx ") {
                    let parts: Vec<&str> = line["set -gx ".len()..].splitn(2, ' ').collect();
                    if parts.len() == 2 {
                        let k = parts[0].trim().to_string();
                        let v = parts[1].trim().trim_matches('"').trim_matches('\'').to_string();
                        if !k.is_empty() && !v.is_empty() {
                            creds.insert(k, v);
                        }
                    }
                } else if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim().to_string();
                    let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
                    if !k.is_empty() && !v.is_empty() {
                        creds.insert(k, v);
                    }
                }
            }
        }
    }

    // 2. Fallback: Laya legacy credentials file ~/.local/share/laya/credentials.json
    let rdr_creds_path = PathBuf::from(&home).join(".local/share/laya/credentials.json");
    if let Ok(content) = fs::read_to_string(rdr_creds_path) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(ds_key) = val.get("deepseek").and_then(|d| d.get("key")).and_then(|k| k.as_str()) {
                creds.entry("DEEPSEEK_API_KEY".into()).or_insert_with(|| ds_key.trim().into());
            }
            if let Some(gem_key) = val.get("gemini").and_then(|d| d.get("key")).and_then(|k| k.as_str()) {
                creds.entry("GEMINI_API_KEY".into()).or_insert_with(|| gem_key.trim().into());
            }
            if let Some(or_key) = val.get("openrouter").and_then(|d| d.get("key")).and_then(|k| k.as_str()) {
                creds.entry("OPENROUTER_API_KEY".into()).or_insert_with(|| or_key.trim().into());
            }
        }
    }

    // 3. Process environment variables override
    for (k, v) in std::env::vars() {
        if !v.is_empty() {
            creds.insert(k, v);
        }
    }

    // 4. providers.toml can switch a provider off while its keys stay in the vault.
    super::providers::apply_provider_config(&mut creds);

    creds
}

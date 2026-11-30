use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
};

pub fn load_active_routing() -> HashMap<String, String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let path = PathBuf::from(home).join(".local/share/laya/models_catalog.json");
    if let Ok(content) = fs::read_to_string(path) {
        if let Ok(val) = serde_json::from_str::<Value>(&content) {
            if let Some(obj) = val.get("active_routing").and_then(|r| r.as_object()) {
                let mut map = HashMap::new();
                for (k, v) in obj {
                    if let Some(s) = v.as_str() {
                        map.insert(k.to_lowercase(), s.trim().to_string());
                    }
                }
                return map;
            }
        }
    }
    HashMap::new()
}

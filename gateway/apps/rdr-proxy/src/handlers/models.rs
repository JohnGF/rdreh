use crate::prelude::*;
use crate::state::AppState;
use rdr_gateway::routing::free_pool::{pool, resolve_pool_id};
use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};

const ROUTING_ALIASES: &[&str] = &[
    "auto",
    "free",
    "normal",
    "brain",
    "heavy",
    "flash_lite",
    "flash",
    "thinking",
    "pro",
    "iaedu",
    "openrouter/free",
    "coder",
    "coder-pro",
];

#[derive(Deserialize)]
struct MistralCatalog {
    data: Vec<MistralModel>,
}

#[derive(Deserialize)]
struct MistralModel {
    id: String,
    capabilities: Option<MistralCapabilities>,
}

#[derive(Deserialize)]
struct MistralCapabilities {
    #[serde(default)]
    completion_chat: bool,
}

async fn mistral_catalog(state: &AppState, key: &str) -> reqwest::Result<MistralCatalog> {
    state
        .client
        .get("https://api.mistral.ai/v1/models")
        .bearer_auth(key)
        .timeout(Duration::from_secs(3))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
}

pub(crate) async fn list_models(State(state): State<AppState>) -> Json<Value> {
    let catalog = match state.credentials.get("MISTRAL_API_KEY") {
        Some(key) => match mistral_catalog(&state, key).await {
            Ok(catalog) => Some(catalog),
            Err(error) => {
                warn!(status = ?error.status(), timeout = error.is_timeout(), "Mistral model discovery failed");
                None
            }
        },
        None => None,
    };

    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let model = |id: &str, owner: &str| json!({ "id": id, "object": "model", "created": now, "owned_by": owner });
    let policy = state.model_policy.read().unwrap();
    let mut models = BTreeMap::new();
    for entry in pool() {
        if let Some(backend) = resolve_pool_id(&entry.id, &state.credentials) {
            if catalog.is_some() && backend.provider == "Mistral AI" {
                continue;
            }
            let selectable =
                resolve_explicit_model(&entry.id, &state.credentials).is_some_and(|target| {
                    target.url == backend.url
                        && target.model == backend.model
                        && target.headers == backend.headers
                });
            if selectable
                && !ROUTING_ALIASES.contains(&entry.id.as_str())
                && policy.blocks(&entry.id, Some(&backend.model)).is_none()
            {
                models.insert(entry.id.clone(), model(&entry.id, &backend.provider));
            }
        }
    }
    for entry in catalog.into_iter().flat_map(|catalog| catalog.data) {
        if !entry
            .capabilities
            .is_some_and(|capabilities| capabilities.completion_chat)
        {
            continue;
        }
        let id = format!("mistral/{}", entry.id);
        // Keep familiar Mistral IDs when they already route directly. Namespace
        // hosted third-party IDs so they reach Mistral instead of another provider.
        let id = match resolve_explicit_model(&entry.id, &state.credentials) {
            Some(backend) if backend.provider == "Mistral AI" => entry.id.as_str(),
            _ => &id,
        };
        if policy.blocks(id, Some(&entry.id)).is_none() {
            models.insert(id.to_string(), model(id, "mistralai"));
        }
    }
    let mut data: Vec<_> = ROUTING_ALIASES.iter().map(|id| model(id, "laya")).collect();
    data.extend(models.into_values());
    Json(json!({ "object": "list", "data": data }))
}

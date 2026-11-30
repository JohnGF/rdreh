//! `/free-pool`: the model roster (free and paid) and each entry's live state.

use crate::prelude::*;
use crate::state::AppState;
use rdr_gateway::routing::free_pool::{policy_path, pool, resolve_pool_id, save_policy, ModelPolicy};
use rdr_gateway::routing::peak::{peak_for, schedules};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub(crate) struct ModelListReq {
    #[serde(default)]
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) models: Vec<String>,
}

impl ModelListReq {
    fn items(self) -> Vec<String> {
        let mut out = self.models;
        if let Some(m) = self.model {
            out.push(m);
        }
        out.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ClearPolicyReq {
    #[serde(default = "default_clear_target")]
    pub(crate) list: String,
}

fn default_clear_target() -> String {
    "all".to_string()
}

fn policy_json(policy: &ModelPolicy) -> Value {
    json!({
        "blacklist": policy.blacklist.iter().cloned().collect::<Vec<_>>(),
        "whitelist": policy.whitelist.iter().cloned().collect::<Vec<_>>(),
        "policy_file": policy_path().map(|p| p.display().to_string()),
    })
}

/// `GET /free-pool` lists entries best-first with `state`: `ready`, or why the
/// entry would be skipped right now (blacklisted, not whitelisted, no credentials, cooldown, budget, …),
/// plus the provider's peak window and this hour's learned congestion.
pub(crate) async fn free_pool_status(State(state): State<AppState>) -> Json<Value> {
    let policy = state.model_policy.read().unwrap().clone();
    let mut entries: Vec<_> = pool().iter().collect();
    entries.sort_by(|a, b| b.quality.cmp(&a.quality));
    let rows: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            let backend = resolve_pool_id(&e.id, &state.credentials);
            let status = if let Some(reason) = policy.blocks(&e.id, backend.as_ref().map(|b| b.model.as_str())) {
                reason.to_string()
            } else {
                match &backend {
                    None => "no credentials".to_string(),
                    Some(b) => crate::circuit::backend_status(&state, b, 0).unwrap_or_else(|| "ready".into()),
                }
            };
            let now = rdr_gateway::clock::UtcParts::now();
            let peak = backend.as_ref().and_then(|b| peak_for(schedules(), b, &now));
            let busy = backend.as_ref().and_then(|b| state.congestion.slot(b));
            json!({
                "id": e.id,
                "class": e.class,
                "cost": e.cost(),
                "tools": e.tools,
                "context": e.context,
                "quality": e.quality,
                "model": backend.as_ref().map(|b| b.model.clone()),
                "provider": backend.as_ref().map(|b| b.provider.clone()),
                "state": status,
                "peak_minutes_left": peak.map(|(_, left)| left),
                "this_hour": busy.map(|s| json!({
                    "samples": s.samples,
                    "slow_rate": (s.bad_rate * 100.0).round() / 100.0,
                    "demoted": s.congested(),
                })),
            })
        })
        .collect();
    let ready = rows.iter().filter(|r| r["state"] == "ready").count();
    Json(json!({
        "ready": ready,
        "total": rows.len(),
        "blacklist": policy.blacklist.iter().cloned().collect::<Vec<_>>(),
        "whitelist": policy.whitelist.iter().cloned().collect::<Vec<_>>(),
        "pool": rows,
    }))
}

pub(crate) async fn get_model_policy(State(state): State<AppState>) -> Json<Value> {
    let policy = state.model_policy.read().unwrap().clone();
    Json(policy_json(&policy))
}

fn mutate_policy(state: &AppState, f: impl FnOnce(&mut ModelPolicy)) -> Response {
    let snapshot = {
        let mut policy = state.model_policy.write().unwrap();
        f(&mut policy);
        policy.clone()
    };
    if let Err(err) = save_policy(&snapshot) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "status": "error", "error": err })),
        )
            .into_response();
    }
    Json(json!({
        "status": "ok",
        "blacklist": snapshot.blacklist.iter().cloned().collect::<Vec<_>>(),
        "whitelist": snapshot.whitelist.iter().cloned().collect::<Vec<_>>(),
        "policy_file": policy_path().map(|p| p.display().to_string()),
    }))
    .into_response()
}

pub(crate) async fn blacklist_models(
    State(state): State<AppState>,
    Json(req): Json<ModelListReq>,
) -> Response {
    let items = req.items();
    mutate_policy(&state, |p| {
        for item in items {
            p.whitelist.remove(&item);
            p.blacklist.insert(item);
        }
    })
}

pub(crate) async fn unblacklist_models(
    State(state): State<AppState>,
    Json(req): Json<ModelListReq>,
) -> Response {
    let items = req.items();
    mutate_policy(&state, |p| {
        for item in items {
            p.blacklist.remove(&item);
        }
    })
}

pub(crate) async fn whitelist_models(
    State(state): State<AppState>,
    Json(req): Json<ModelListReq>,
) -> Response {
    let items = req.items();
    mutate_policy(&state, |p| {
        for item in items {
            p.blacklist.remove(&item);
            p.whitelist.insert(item);
        }
    })
}

pub(crate) async fn unwhitelist_models(
    State(state): State<AppState>,
    Json(req): Json<ModelListReq>,
) -> Response {
    let items = req.items();
    mutate_policy(&state, |p| {
        for item in items {
            p.whitelist.remove(&item);
        }
    })
}

pub(crate) async fn clear_model_policy(
    State(state): State<AppState>,
    Json(req): Json<ClearPolicyReq>,
) -> Response {
    let target = req.list.trim().to_ascii_lowercase();
    mutate_policy(&state, |p| match target.as_str() {
        "blacklist" => p.blacklist.clear(),
        "whitelist" => p.whitelist.clear(),
        _ => {
            p.blacklist.clear();
            p.whitelist.clear();
        }
    })
}

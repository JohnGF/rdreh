use crate::prelude::*;
use crate::state::AppState;
use rdr_gateway::{drop_cooldowns_for_tag, persist_account_states, reset_account_state};

pub(crate) async fn reset_all_credentials(State(state): State<AppState>) -> impl IntoResponse {
    let (cleared, snapshot) = {
        let mut map = state.account_states.lock().unwrap();
        let cleared = reset_account_state(&mut map, None);
        (cleared, map.clone())
    };
    let cleared = cleared + state.disabled_keys.lock().unwrap().clear(None);
    persist_account_states(&snapshot);
    Json(json!({ "status": "ok", "cleared": cleared }))
}

pub(crate) async fn reset_credential(
    State(state): State<AppState>,
    Path(tag): Path<String>,
) -> Response {
    let (removed, snapshot) = {
        let mut map = state.account_states.lock().unwrap();
        let removed = reset_account_state(&mut map, Some(&tag));
        (removed, map.clone())
    };
    let removed = removed + state.disabled_keys.lock().unwrap().clear(Some(&tag));
    if removed == 0 {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "status": "not_found", "tag": tag })),
        )
            .into_response();
    }
    {
        let mut cooldowns = state.cooldowns.lock().unwrap();
        drop_cooldowns_for_tag(&mut cooldowns, &tag);
    }
    persist_account_states(&snapshot);
    Json(json!({ "status": "ok", "cleared": removed })).into_response()
}

/// Credentials currently off: auth failures (with their re-probe countdown)
/// and accounts marked out of credits.
pub(crate) async fn list_credentials(State(state): State<AppState>) -> impl IntoResponse {
    let disabled = state.disabled_keys.lock().unwrap().list(std::time::Instant::now());
    let no_credits = state.account_states.lock().unwrap().clone();
    Json(json!({ "disabled_keys": disabled, "no_credits": no_credits }))
}

//! Background loop over provider-cache sessions: warns before entries lapse
//! and sends the keepalives the user armed (or `LAYA_CACHE_KEEPALIVE=auto` allows).

use crate::prelude::*;
use crate::state::AppState;
use crate::telegram::{render, Event, Telegram};
use rdr_gateway::cache::sessions::{CacheAction, Replay, SessionView};

const TICK: std::time::Duration = std::time::Duration::from_secs(5);

/// Starts the watcher (and the Telegram poller when configured).
pub(crate) fn spawn(state: AppState) {
    let telegram = Telegram::from_credentials(&state.credentials).map(std::sync::Arc::new);
    match &telegram {
        Some(tg) => {
            info!("cache watch: Telegram notifications enabled");
            tokio::spawn(tg.clone().poll(state.clone()));
        }
        None => info!("cache watch: Telegram not configured (LAYA_TELEGRAM_BOT_TOKEN / LAYA_TELEGRAM_CHAT_ID)"),
    }
    info!("cache watch: keepalive policy {:?}", state.cache_watch.policy);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(TICK);
        loop {
            tick.tick().await;
            for action in state.cache_sessions.tick(std::time::Instant::now(), &state.cache_watch) {
                match action {
                    CacheAction::Warn(v) => {
                        info!("cache watch: {} expires in {}s ({} tokens cached)", v.label, v.expires_in_secs.unwrap_or(0), v.prefix_tokens);
                        notify(&state, telegram.as_deref(), &v, Event::Warn).await;
                    }
                    CacheAction::Expired(v) => {
                        info!("cache watch: {} cache expired", v.label);
                        notify(&state, telegram.as_deref(), &v, Event::Expired).await;
                    }
                    CacheAction::Ping { session, replay } => {
                        let state = state.clone();
                        let telegram = telegram.clone();
                        tokio::spawn(async move {
                            let (view, event) = ping(&state, &session, &replay).await;
                            if let Some(v) = view {
                                notify(&state, telegram.as_deref(), &v, event).await;
                            }
                        });
                    }
                }
            }
        }
    });
}

async fn notify(state: &AppState, telegram: Option<&Telegram>, v: &SessionView, event: Event) {
    let Some(tg) = telegram else { return };
    let (text, buttons) = render(v, event, &state.cache_watch);
    let notice = tg.post(v.notice.as_deref(), &text, buttons).await;
    state.cache_sessions.set_notice(&v.id, notice);
}

/// Sends one keepalive and records its result.
async fn ping(state: &AppState, session: &SessionView, replay: &Replay) -> (Option<SessionView>, Event) {
    let started = std::time::Instant::now();
    let mut req = state.client.post(rdr_gateway::providers::upstream_url(&replay.url)).json(replay.body.as_ref());
    for (k, v) in &replay.headers {
        req = req.header(k, v);
    }
    let usage = match req.send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<Value>().await {
            Ok(v) => rdr_gateway::cache::parse_usage(v.get("usage")),
            Err(e) => {
                warn!("cache watch: keepalive for {} returned unreadable body: {}", session.label, e);
                None
            }
        },
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            warn!("cache watch: keepalive for {} failed: HTTP {} {}", session.label, status, text.chars().take(300).collect::<String>());
            None
        }
        Err(e) => {
            warn!("cache watch: keepalive for {} failed: {}", session.label, e.without_url());
            None
        }
    };
    match &usage {
        Some(u) => info!(
            "cache watch: kept {} warm ({} read, {} written)",
            session.label, u.cached_tokens, u.cache_write_tokens
        ),
        None => {}
    }
    let event = if usage.is_some() { Event::Pinged } else { Event::PingFailed };
    (state.cache_sessions.finish_ping(&session.id, usage.as_ref(), started), event)
}

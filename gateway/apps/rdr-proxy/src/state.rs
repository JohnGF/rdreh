//! Shared proxy state: HTTP client, credential snapshot, the tier limiter, and
//! the credential bookkeeping that the cooldown module borrows.

use rdr_gateway::{
    config::load_provider_config, load_account_states, persist_account_states, prune_account_states,
    routing::free_pool::{load_policy, ModelPolicy},
    AccountState, Budgets, CallRecord, CredentialTracking, DisabledKeys, EmbeddedModel, ProviderLimiter,
    ResponseCache,
};

/// Persisted account state minus entries for keys no longer configured
/// (rotated in the vault, or their provider disabled in providers.toml).
fn live_account_states(credentials: &HashMap<String, String>) -> HashMap<String, AccountState> {
    let mut states = load_account_states();
    let removed = prune_account_states(&mut states, credentials.values().map(String::as_str));
    if !removed.is_empty() {
        tracing::info!(
            "[account-state] Dropped {} entr{} for credentials no longer configured: {}",
            removed.len(),
            if removed.len() == 1 { "y" } else { "ies" },
            removed.join(", ")
        );
        persist_account_states(&states);
    }
    states
}
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
    time::Instant,
};

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) client: reqwest::Client,
    pub(crate) embedded_model: Option<Arc<EmbeddedModel>>,
    pub(crate) rdr_url: String,
    pub(crate) credentials: Arc<HashMap<String, String>>,
    pub(crate) history: Arc<Mutex<Vec<CallRecord>>>,
    pub(crate) disabled_keys: Arc<Mutex<DisabledKeys>>,
    pub(crate) cooldowns: Arc<Mutex<HashMap<String, Instant>>>,
    pub(crate) transient_failures: Arc<Mutex<HashMap<String, Vec<Instant>>>>,
    /// Pre-flight TPM/RPM/RPD budgets from `providers.toml` `limits`.
    pub(crate) budgets: Arc<Budgets>,
    pub(crate) account_states: Arc<Mutex<HashMap<String, AccountState>>>,
    pub(crate) cache: Arc<ResponseCache>,
    pub(crate) limiter: ProviderLimiter,
    pub(crate) tool_filter: Arc<crate::handlers::tool_filter::ToolFilterState>,
    /// Provider prompt-cache windows per conversation (see `cache_watch`).
    pub(crate) cache_sessions: rdr_gateway::cache::sessions::CacheSessions,
    pub(crate) cache_watch: Arc<rdr_gateway::cache::sessions::WatchConfig>,
    pub(crate) congestion: Arc<crate::congestion::Congestion>,
    /// Daily prompt-cache totals per provider (`/cache-stats`).
    pub(crate) cache_stats: Arc<crate::cache_stats::CacheStatsStore>,
    /// Live blacklist/whitelist policy for pool routing (`/v1/laya/models/policy`).
    pub(crate) model_policy: Arc<RwLock<ModelPolicy>>,
}

impl AppState {
    pub(crate) fn new(
        credentials: Arc<HashMap<String, String>>,
        embedded_model: Option<Arc<EmbeddedModel>>,
    ) -> Self {
        let budgets = Arc::new(Budgets::new(&load_provider_config(), &credentials));
        let account_states = live_account_states(&credentials);
        Self {
            budgets,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .unwrap(),
            embedded_model,
            rdr_url: std::env::var("LAYA_SERVER_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8791/v1/systemone".into()),
            credentials,
            history: Arc::new(Mutex::new(Vec::new())),
            disabled_keys: Arc::new(Mutex::new(DisabledKeys::new())),
            cooldowns: Arc::new(Mutex::new(HashMap::new())),
            transient_failures: Arc::new(Mutex::new(HashMap::new())),
            account_states: Arc::new(Mutex::new(account_states)),
            cache: Arc::new(ResponseCache::new(200, 3600)),
            limiter: ProviderLimiter::new(),
            tool_filter: Arc::new(crate::handlers::tool_filter::ToolFilterState::new()),
            cache_sessions: rdr_gateway::cache::sessions::CacheSessions::new(),
            cache_watch: Arc::new(rdr_gateway::cache::sessions::WatchConfig::from_env()),
            congestion: Arc::new(crate::congestion::Congestion::load()),
            cache_stats: Arc::new(crate::cache_stats::CacheStatsStore::load()),
            model_policy: Arc::new(RwLock::new(load_policy())),
        }
    }

    /// Borrowed view for [`rdr_gateway::handle_backend_error`].
    pub(crate) fn tracking(&self) -> CredentialTracking<'_> {
        CredentialTracking {
            disabled_keys: &self.disabled_keys,
            account_states: &self.account_states,
            cooldowns: &self.cooldowns,
            transient_failures: &self.transient_failures,
            budgets: &self.budgets,
        }
    }
}


use super::cooldown::{
    classify_backend_error, extract_retry_after, merge_cooldown, relayed_upstream, CooldownClass, Failover,
};
use super::*;
use axum::http::{HeaderValue, StatusCode};
use std::time::Duration;
    #[test]
    fn test_extract_retry_after_google_rpc() {
        let headers = HeaderMap::new();
        let body = r#"{
            "error": {
                "code": 429,
                "message": "Resource has been exhausted",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "30s"
                    }
                ]
            }
        }"#;
        assert_eq!(extract_retry_after(&headers, body), Some(30));
    }

    #[test]
    fn test_extract_retry_after_header() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("45"));
        let body = "Rate limit exceeded";
        assert_eq!(extract_retry_after(&headers, body), Some(45));
    }

    #[test]
    fn test_extract_retry_after_fallback_string() {
        let headers = HeaderMap::new();
        let body = r#"{"msg": "too many requests", "retryDelay": "60s"}"#;
        assert_eq!(extract_retry_after(&headers, body), Some(60));
    }

    #[test]
    fn test_extract_retry_after_none() {
        let headers = HeaderMap::new();
        let body = "Internal server error";
        assert_eq!(extract_retry_after(&headers, body), None);
    }

    fn test_backend(auth: Option<&str>) -> BackendTarget {
        let mut headers = HeaderMap::new();
        if let Some(value) = auth {
            headers.insert("Authorization", HeaderValue::from_str(value).unwrap());
        }
        BackendTarget {
            name: "test".into(),
            provider: "Google".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: "gemini-3.8-flash".into(),
            headers,
        }
    }

    #[test]
    fn test_cooldown_key_scoped_per_credential() {
        let a = test_backend(Some("Bearer student-key-aaa"));
        let b = test_backend(Some("Bearer paid-key-bbb"));
        assert_ne!(backend_cooldown_key(&a), backend_cooldown_key(&b));
        assert!(backend_cooldown_key(&a).contains(&credential_tag(&a.headers)));
        assert_eq!(credential_tag(&HeaderMap::new()), "anon");
        // Same credential, same backend -> stable key.
        assert_eq!(backend_cooldown_key(&a), backend_cooldown_key(&test_backend(Some("Bearer student-key-aaa"))));
    }

    #[test]
    fn test_402_prepayment_wins_over_resource_exhausted() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"code":402,"status":"RESOURCE_EXHAUSTED","message":"Your prepayment credits are depleted."}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::PAYMENT_REQUIRED, &headers, body),
            CooldownClass::Terminal(3600)
        );
        // Precedence is body-driven: a 429 carrying the same billing text is still terminal.
        assert_eq!(
            classify_backend_error(StatusCode::TOO_MANY_REQUESTS, &headers, body),
            CooldownClass::Terminal(3600)
        );
    }

    #[test]
    fn test_429_google_retry_delay() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","retryDelay":"31s"}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::TOO_MANY_REQUESTS, &headers, body),
            CooldownClass::Retryable(31)
        );
    }

    #[test]
    fn test_429_free_tier_billing_wording_is_retryable() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"You exceeded your current quota, please check your plan and billing details."}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::TOO_MANY_REQUESTS, &headers, body),
            CooldownClass::Retryable(30)
        );
    }

    /// 2026-11-03: a spent 20-RPD free key said "retry in 14h" but was
    /// clamped to 600s and re-hit all day. Per-minute windows stay short.
    #[test]
    fn test_429_daily_quota_honours_long_retry_delay() {
        let headers = HeaderMap::new();
        let daily = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"Quota exceeded for metric: generativelanguage.googleapis.com/generate_content_free_tier_requests, limit: 20, model: gemini-3.6-flash, description: Generate content requests per day limit exceeded on Free Tier.","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier","quotaValue":"20"}]},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"51885s"}]}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::TOO_MANY_REQUESTS, &headers, daily),
            CooldownClass::Retryable(51885)
        );
        let no_hint = r#"{"error":{"code":429,"details":[{"violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]}]}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::TOO_MANY_REQUESTS, &headers, no_hint),
            CooldownClass::Retryable(3600)
        );
        let per_minute = r#"{"error":{"code":429,"message":"Generate content input tokens per minute limit exceeded on Free Tier.","details":[{"violations":[{"quotaId":"GenerateContentInputTokensPerModelPerMinute-FreeTier"}]},{"retryDelay":"5000s"}]}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::TOO_MANY_REQUESTS, &headers, per_minute),
            CooldownClass::Retryable(600),
            "per-minute windows keep the 10 min ceiling"
        );
        // OpenRouter's key-wide free-model daily cap (journal 2026-10-20).
        let openrouter = r#"{"error":{"code":429,"message":"Rate limit exceeded: free-models-per-day-high-balance. "}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::TOO_MANY_REQUESTS, &headers, openrouter),
            CooldownClass::Retryable(3600)
        );
    }

    #[test]
    fn test_anthropic_unscoped_workspace_disables_key() {
        let headers = HeaderMap::new();
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"This API key is not scoped to a workspace, so this request must include the anthropic-workspace-id header with the ID of the workspace to use."}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::BAD_REQUEST, &headers, body),
            CooldownClass::DisabledKey
        );
    }

    /// Real body from 2026-11-03: a deleted Google service account behind an
    /// OpenRouter BYOK integration. Must not disable the OpenRouter key.
    #[test]
    fn test_openrouter_relayed_byok_401_cools_backend_only() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"message":"Provider returned error","code":401,"metadata":{"raw":"{\n  \"error\": {\n    \"code\": 401,\n    \"message\": \"The bound service account is deleted or disabled. The service account bound to the API key must be active.\",\n    \"status\": \"UNAUTHENTICATED\",\n    \"details\": [{\"reason\": \"ACCOUNT_STATE_INVALID\"}]\n  }\n}\n","provider_name":"Google AI Studio","is_byok":true}}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::UNAUTHORIZED, &headers, body),
            CooldownClass::UpstreamAuth(3600)
        );
        assert_eq!(relayed_upstream(body), Some(("Google AI Studio".into(), true)));
    }

    #[test]
    fn test_openrouter_relayed_non_byok_401_is_short() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"message":"Provider returned error","code":401,"metadata":{"raw":"unauthenticated","provider_name":"SomeHost"}}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::UNAUTHORIZED, &headers, body),
            CooldownClass::UpstreamAuth(300)
        );
    }

    #[test]
    fn test_openrouter_own_401_still_disables_key() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"message":"No auth credentials found","code":401}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::UNAUTHORIZED, &headers, body),
            CooldownClass::DisabledKey
        );
    }

    #[test]
    fn test_openrouter_relayed_rate_limit_stays_retryable() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"message":"Provider returned error","code":429,"metadata":{"raw":"Rate limit exceeded","provider_name":"Chutes"}}}"#;
        assert!(matches!(
            classify_backend_error(StatusCode::TOO_MANY_REQUESTS, &headers, body),
            CooldownClass::Retryable(_)
        ));
    }

    #[test]
    fn test_openrouter_key_limit_is_terminal() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"message":"Key limit exceeded (total limit). Manage it using https://openrouter.ai/workspaces/default/keys","code":403}}"#;
        assert_eq!(
            classify_backend_error(StatusCode::FORBIDDEN, &headers, body),
            CooldownClass::Terminal(3600)
        );
    }

    #[test]
    fn test_credential_key_reads_x_api_key() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("sk-ant-test"));
        assert_eq!(credential_key(&headers), Some("sk-ant-test"));
        assert_ne!(credential_tag(&headers), "anon");
        headers.insert("Authorization", HeaderValue::from_static("Bearer abc"));
        assert_eq!(credential_key(&headers), Some("abc"));
    }

    #[test]
    fn test_cooldown_merge_never_shortens() {
        let now = Instant::now();
        let existing = now + Duration::from_secs(3600);
        let merged = merge_cooldown(Some(existing), now + Duration::from_secs(30));
        assert_eq!(merged, existing);
        assert!(merged.duration_since(now) >= Duration::from_secs(3600));
        // Missing entry keeps the new expiry; a later expiry replaces the old one.
        let later = now + Duration::from_secs(7200);
        assert_eq!(merge_cooldown(None, existing), existing);
        assert_eq!(merge_cooldown(Some(existing), later), later);
    }

    #[test]
    fn test_402_marks_account_no_credits() {
        let headers = HeaderMap::new();
        let fake_key = ["AI", "za", "Sy", "SYNTHETIC", "0123456789abcdef"].concat();
        let body = serde_json::json!({
            "error": {
                "code": 402,
                "message": format!("Your prepayment credits are depleted for key {}.", fake_key)
            }
        })
        .to_string();
        assert_eq!(
            classify_backend_error(StatusCode::PAYMENT_REQUIRED, &headers, &body),
            CooldownClass::Terminal(3600)
        );

        let b = test_backend(Some("Bearer paid-key-bbb"));
        let states = Mutex::new(HashMap::new());
        let detail = extract_error_detail(&body);
        let tag = record_account_state(&states, &b, &detail, 1_700_000_000)
            .expect("first insert should mark the credential");

        let map = states.lock().unwrap();
        let entry = map.get(&tag).expect("entry stored under credential tag");
        assert_eq!(entry.reason, "no_credits");
        assert!(!entry.detail.is_empty());
        assert!(entry.detail.contains("prepayment"));
        assert!(!entry.detail.contains(&fake_key));
        assert!(!entry.detail.contains("AIza"));
        assert_eq!(entry.model, "gemini-3.8-flash");
    }

    #[test]
    fn test_account_state_keeps_earliest_since() {
        let b = test_backend(Some("Bearer paid-key-bbb"));
        let states = Mutex::new(HashMap::new());
        let first = record_account_state(&states, &b, "depleted", 1_700_000_000);
        assert!(first.is_some());
        let second = record_account_state(&states, &b, "depleted again", 1_800_000_000);
        assert!(second.is_none());

        let map = states.lock().unwrap();
        let entry = map.get(&credential_tag(&b.headers)).unwrap();
        assert_eq!(entry.since_unix, 1_700_000_000);
        assert_eq!(entry.detail, "depleted");
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn test_credential_scoped_exhaustion_filter() {
        let paid = test_backend(Some("Bearer paid-key-bbb"));
        let free = test_backend(Some("Bearer student-key-aaa"));
        let mut states = HashMap::new();
        states.insert(
            credential_tag(&paid.headers),
            AccountState {
                reason: "no_credits".into(),
                detail: "depleted".into(),
                model: paid.model.clone(),
                since_unix: 1_700_000_000,
            },
        );

        assert!(credential_is_exhausted(&states, &paid));
        // Identical url+model but a different credential must stay eligible.
        assert!(!credential_is_exhausted(&states, &free));
        assert_eq!(paid.url, free.url);
        assert_eq!(paid.model, free.model);
    }

    #[test]
    fn exhausted_openrouter_key_still_serves_free_models() {
        let creds: HashMap<String, String> = [("OPENROUTER_API_KEY".to_string(), "sk-or-test".to_string())].into();
        let paid = crate::providers::openrouter::openrouter_model(&creds, "deepseek/deepseek-v4.1-flash-1017").unwrap();
        let mut states = HashMap::new();
        states.insert(
            credential_tag(&paid.headers),
            AccountState {
                reason: "no_credits".into(),
                detail: "Key limit exceeded (total limit)".into(),
                model: paid.model.clone(),
                since_unix: 1_700_000_000,
            },
        );
        assert!(credential_is_exhausted(&states, &paid));
        for free in [
            crate::providers::openrouter::openrouter_free(&creds).unwrap(),
            crate::providers::openrouter::openrouter_model(&creds, "nvidia/nemotron-3.5-lightning:free").unwrap(),
        ] {
            assert!(!credential_is_exhausted(&states, &free), "{}", free.model);
        }
    }

    /// A key rotated in the vault leaves an entry no backend can ever match.
    #[test]
    fn test_prune_account_states_drops_unconfigured_keys() {
        let state = |model: &str| AccountState {
            reason: "no_credits".into(),
            detail: String::new(),
            model: model.into(),
            since_unix: 0,
        };
        let mut states = HashMap::from([
            (token_tag("live-key"), state("deepseek-chat")),
            (token_tag("old-key"), state("deepseek-chat")),
            ("deadbeef".to_string(), state("gemini")),
        ]);
        let removed = prune_account_states(&mut states, ["live-key\n", "unrelated"]);
        let mut expected = vec![token_tag("old-key"), "deadbeef".to_string()];
        expected.sort();
        assert_eq!(removed, expected);
        assert_eq!(states.len(), 1);
        assert!(states.contains_key(&token_tag("live-key")), "vault values are trimmed like headers");
    }

    #[test]
    fn test_reset_account_state_helpers() {
        let tag = "deadbeef";
        let mut states = HashMap::new();
        states.insert(
            tag.to_string(),
            AccountState {
                reason: "no_credits".into(),
                detail: "depleted".into(),
                model: "m".into(),
                since_unix: 1,
            },
        );
        states.insert(
            "cafebabe".to_string(),
            AccountState {
                reason: "no_credits".into(),
                detail: "depleted".into(),
                model: "m".into(),
                since_unix: 2,
            },
        );

        assert_eq!(reset_account_state(&mut states, Some("nope")), 0);
        assert_eq!(reset_account_state(&mut states, Some(tag)), 1);
        assert_eq!(states.len(), 1);
        assert!(!states.contains_key(tag));
        assert_eq!(reset_account_state(&mut states, None), 1);
        assert!(states.is_empty());

        let now = Instant::now();
        let mut cooldowns = HashMap::new();
        cooldowns.insert(format!("https://x/v1:m:{}", tag), now);
        cooldowns.insert("https://x/v1:m:cafebabe".to_string(), now);
        drop_cooldowns_for_tag(&mut cooldowns, tag);
        assert_eq!(cooldowns.len(), 1);
        assert!(cooldowns.contains_key("https://x/v1:m:cafebabe"));
    }

    #[test]
    fn test_account_state_persistence_round_trip() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rdr_account_state_test_{}_{}.json",
            std::process::id(),
            unique
        ));
        let _ = std::fs::remove_file(&path);

        let mut states = HashMap::new();
        states.insert(
            "deadbeef".to_string(),
            AccountState {
                reason: "no_credits".into(),
                detail: "prepayment credits are depleted".into(),
                model: "gemini-2.5-pro".into(),
                since_unix: 1_700_000_000,
            },
        );
        persist_account_states_to(&path, &states).expect("write should succeed");

        let loaded = load_account_states_from(&path);
        assert_eq!(loaded.len(), 1);
        let entry = loaded.get("deadbeef").expect("entry should round-trip");
        assert_eq!(entry.reason, "no_credits");
        assert_eq!(entry.detail, "prepayment credits are depleted");
        assert_eq!(entry.model, "gemini-2.5-pro");
        assert_eq!(entry.since_unix, 1_700_000_000);

        let _ = std::fs::remove_file(&path);
    }

    fn tracking_maps() -> (
        Mutex<DisabledKeys>,
        Mutex<HashMap<String, AccountState>>,
        Mutex<HashMap<String, Instant>>,
        Mutex<HashMap<String, Vec<Instant>>>,
    ) {
        Default::default()
    }

    #[test]
    fn test_5xx_and_overload_are_transient() {
        let headers = HeaderMap::new();
        for (status, body) in [
            (StatusCode::INTERNAL_SERVER_ERROR, "oops"),
            (StatusCode::SERVICE_UNAVAILABLE, ""),
            (StatusCode::from_u16(529).unwrap(), r#"{"type":"overloaded_error"}"#),
            (StatusCode::REQUEST_TIMEOUT, ""),
        ] {
            assert_eq!(classify_backend_error(status, &headers, body), CooldownClass::Transient, "{status}");
        }
        // A 503 carrying quota wording is still a rate limit.
        assert!(matches!(
            classify_backend_error(StatusCode::SERVICE_UNAVAILABLE, &headers, "RESOURCE_EXHAUSTED"),
            CooldownClass::Retryable(_)
        ));
    }

    #[test]
    fn test_404_model_is_misconfigured() {
        let headers = HeaderMap::new();
        let body = r#"{"error":{"message":"No endpoints found for anthropic/claude-x."}}"#;
        assert!(matches!(
            classify_backend_error(StatusCode::NOT_FOUND, &headers, body),
            CooldownClass::Misconfigured(_)
        ));
    }

    #[test]
    fn test_transient_cooldown_after_allowed_fails() {
        let (disabled, accounts, cooldowns, transient) = tracking_maps();
        let tracking = CredentialTracking {
            disabled_keys: &disabled,
            account_states: &accounts,
            cooldowns: &cooldowns,
            transient_failures: &transient,
            budgets: &Budgets::default(),
        };
        let b = test_backend(Some("Bearer k"));
        let headers = HeaderMap::new();
        for _ in 0..cooldown::TRANSIENT_ALLOWED_FAILS - 1 {
            assert_eq!(
                handle_backend_error("t", &b, StatusCode::BAD_GATEWAY, &headers, "", &tracking),
                Failover::Next
            );
        }
        assert!(cooldowns.lock().unwrap().is_empty(), "one blip must not cool a backend down");
        handle_transport_failure("t", &b, &tracking);
        assert!(cooldowns.lock().unwrap().contains_key(&backend_cooldown_key(&b)));
        assert!(transient.lock().unwrap().is_empty(), "counter resets once tripped");
    }

    /// OpenRouter's free-model limits span every `:free` model on the key:
    /// one 429 must cool the pool, not leave the next eight models to find out.
    #[test]
    fn test_pooled_rate_limit_cools_the_whole_pool() {
        let (disabled, accounts, cooldowns, transient) = tracking_maps();
        let creds = HashMap::from([("OPENROUTER_API_KEY".to_string(), "or-key".to_string())]);
        let cfg = crate::config::ProvidersConfig::parse(
            "[[openrouter.limits]]\nmodel = \"*:free\"\npool = \"or-free\"\n",
        )
        .unwrap();
        let budgets = Budgets::new(&cfg, &creds);
        let tracking = CredentialTracking {
            disabled_keys: &disabled,
            account_states: &accounts,
            cooldowns: &cooldowns,
            transient_failures: &transient,
            budgets: &budgets,
        };
        let free = |model: &str| BackendTarget {
            model: model.into(),
            url: "https://openrouter.ai/api/v1/chat/completions".into(),
            ..test_backend(Some("Bearer or-key"))
        };
        let pool = budgets.pool_key(&free("a:free")).unwrap();
        assert_eq!(pool, budgets.pool_key(&free("b:free")).unwrap(), "members share one key");
        assert!(budgets.pool_key(&free("paid/model")).is_none());
        let headers = HeaderMap::new();

        // Upstream-relayed 429 (fixture openrouter_relayed_upstream_429): only that model.
        let relayed = r#"{"error":{"message":"Provider returned error","code":429,"metadata":{"raw":"a:free is temporarily rate-limited upstream.","provider_name":"Phala","is_byok":false}}}"#;
        handle_backend_error("t", &free("a:free"), StatusCode::TOO_MANY_REQUESTS, &headers, relayed, &tracking);
        assert!(!cooldowns.lock().unwrap().contains_key(&pool), "relayed upstream limit stays per model");

        // OpenRouter's own daily cap: the whole pool.
        let daily = r#"{"error":{"message":"Rate limit exceeded: free-models-per-day-high-balance. ","code":429,"metadata":{"provider_name":null}}}"#;
        handle_backend_error("t", &free("b:free"), StatusCode::TOO_MANY_REQUESTS, &headers, daily, &tracking);
        let map = cooldowns.lock().unwrap();
        let left = map[&pool].duration_since(Instant::now());
        assert!(left > Duration::from_secs(3500), "pool cooled for the daily wait, got {left:?}");

        drop(map);
        drop_cooldowns_for_tag(&mut cooldowns.lock().unwrap(), &token_tag("or-key"));
        assert!(cooldowns.lock().unwrap().is_empty(), "credential reset clears pool cooldowns too");
    }

    #[test]
    fn test_context_overflow_wordings() {
        for (status, body) in [
            (StatusCode::BAD_REQUEST, "prompt is too long: 250000 tokens > 200000 maximum"),
            (StatusCode::BAD_REQUEST, "This model's maximum context length is 65536 tokens."),
            (StatusCode::BAD_REQUEST, "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576)."),
            (StatusCode::BAD_REQUEST, r#"{"code":"context_length_exceeded"}"#),
            (StatusCode::PAYLOAD_TOO_LARGE, ""),
        ] {
            assert!(is_context_overflow(status, body), "{body}");
        }
        // Groq's 413 is a per-minute token quota, not a context window.
        assert!(!is_context_overflow(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request too large for model on tokens per minute (TPM): Limit 8000"
        ));
        assert!(!is_context_overflow(StatusCode::BAD_REQUEST, "invalid tool schema"));
        assert!(!is_context_overflow(StatusCode::INTERNAL_SERVER_ERROR, "prompt is too long"));
    }

//! Regression tests pinning `profile ∩ prompt` category resolution.
//!
//! History: `resolve_active_categories` used to consult the prompt FIRST and
//! return early whenever it yielded anything. Since `filter_tools_by_prompt`
//! always returns at least `["core"]`, the profile branch was unreachable
//! whenever a prompt was present. Measured effect: `LAYA_MCP_PROFILE=core`
//! plus the prompt "review the kicad board" exposed 31 kicad tools instead
//! of 7.
//!
//! Contract now enforced here: the profile is the CEILING. A prompt may
//! narrow within it and may never widen beyond it.

use rdr_mcp::{Hub, McpGateway, SessionConfig};

#[tokio::test]
async fn test_profile_is_ceiling_for_prompt() {

    // Settings are captured per session, so each profile gets its own
    // session over one shared hub (as the HTTP daemon does).
    let hub = Hub::new();
    let session = |profile: Option<&str>, categories: Option<&str>| {
        McpGateway::session(
            hub.clone(),
            SessionConfig {
                profile: profile.map(str::to_string),
                categories: categories.map(str::to_string),
                prompt_path: "/nonexistent/rdr_ceiling.prompt".to_string(),
                ..SessionConfig::default()
            },
            None,
        )
    };
    let core = vec!["core".to_string()];

    // --- core profile: no prompt-driven escalation ---
    let gw = session(Some("core"), None);

    let c = gw.resolve_active_categories(Some("review the kicad board")).await;
    assert_eq!(c, core, "core must not gain kicad (got {:?})", c);

    let c = gw.resolve_active_categories(Some("draft a linkedin post")).await;
    assert_eq!(c, core, "core must not gain marketing (got {:?})", c);

    let c = gw.resolve_active_categories(Some("deploy via the ci/cd pipeline")).await;
    assert_eq!(c, core, "core must not gain jules (got {:?})", c);

    let c = gw.resolve_active_categories(None).await;
    assert_eq!(c, core, "core with no prompt stays core");

    // --- pcb profile: kicad allowed, unrelated prompts fall back to floor ---
    let gw = session(Some("pcb"), None);
    let pcb = vec!["core".to_string(), "kicad".to_string()];

    let c = gw.resolve_active_categories(Some("check the kicad board drc")).await;
    assert!(c.contains(&"kicad".to_string()), "pcb+kicad prompt keeps kicad");
    assert!(c.contains(&"core".to_string()), "pcb always has core");

    let c = gw.resolve_active_categories(Some("draft a linkedin post")).await;
    assert!(!c.contains(&"marketing".to_string()), "pcb must not gain marketing (got {:?})", c);
    assert_eq!(c, pcb, "pcb floor on foreign prompt");

    let c = gw.resolve_active_categories(None).await;
    assert_eq!(c, pcb, "pcb with no prompt");

    // --- media profile: marketing allowed, kicad not ---
    let gw = session(Some("media"), None);

    let c = gw.resolve_active_categories(Some("draft a linkedin post")).await;
    assert!(c.contains(&"marketing".to_string()), "media+linkedin prompt keeps marketing");

    let c = gw.resolve_active_categories(Some("check the kicad board drc")).await;
    assert!(!c.contains(&"kicad".to_string()), "media must not gain kicad (got {:?})", c);

    // --- full profile: prompt intersection still applies ---
    let gw = session(Some("full"), None);

    let c = gw.resolve_active_categories(Some("draft a linkedin post")).await;
    assert!(c.contains(&"marketing".to_string()), "full+linkedin prompt keeps marketing");
    assert!(!c.contains(&"kicad".to_string()), "full narrows to the prompt (got {:?})", c);

    // --- LAYA_MCP_CATEGORIES overrides the profile ceiling ---
    let gw = session(Some("full"), Some("kicad"));
    let c = gw.resolve_active_categories(Some("draft a linkedin post")).await;
    assert!(!c.contains(&"marketing".to_string()), "explicit categories must gate marketing");
}

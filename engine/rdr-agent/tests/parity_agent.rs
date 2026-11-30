//! Parity between the Rust orchestration port and the Python oracle.
//!
//! `tests/parity/agent_cases.json` is generated from `laya/{email,hooks,presets}.py`,
//! `laya/common.py` (`_resolve_noul_labels`) and `laya/mcp/tools.py` validators by
//! `tests/parity/gen_agent_cases.py`. Every case is deterministic: no weights, no
//! environment reads, no clock.
//!
//! Regenerate with:
//!   uv run --no-project python crates/rdr-agent/tests/parity/gen_agent_cases.py

use std::sync::Arc;

use rdr_agent::email::{clean_email_body, email_state, email_state_with_extra, is_disclaimer};
use rdr_agent::hooks::{
    Hook, HookChain, HookEvent, Usage, aggregate_usage, clear_default_hooks, set_default_hooks,
};
use rdr_agent::presets::{
    noul_labels, resolve_agy_model, resolve_opencode_model, resolve_openrouter_plan,
};
use rdr_agent::tools::{validate_preset, validate_questions, validate_state};
use serde_json::{Value, json};

const FIXTURE: &str = "tests/parity/agent_cases.json";

fn payload() -> Value {
    let path = format!("{}/{}", env!("CARGO_MANIFEST_DIR"), FIXTURE);
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("cannot read {path}: {error}\nRegenerate with gen_agent_cases.py")
    });
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{path} is not valid JSON: {error}"))
}

#[test]
fn email_cleaning_matches_the_oracle() {
    let fixture = payload();
    let cases = fixture["email"].as_array().expect("email cases");
    assert!(cases.len() >= 20, "fixture corpus shrank");
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let body = case["body"].as_str().expect("body");
        let max_chars = case["max_chars"].as_u64().expect("max_chars") as usize;
        assert_eq!(
            clean_email_body(body, max_chars),
            case["cleaned"].as_str().expect("cleaned"),
            "clean_email_body: {name}"
        );
        assert_eq!(
            is_disclaimer(body),
            case["has_disclaimer"].as_bool().expect("has_disclaimer"),
            "is_disclaimer: {name}"
        );

        let subject = case["subject"].as_str();
        let sender = case["sender"].as_str();
        let clean = case["clean"].as_bool().expect("clean");
        let state = email_state(subject.unwrap_or(""), body, sender, clean);
        assert_eq!(
            serde_json::to_value(&state).expect("state"),
            case["state"],
            "email_state: {name}"
        );

        let mut extra = serde_json::Map::new();
        extra.insert("priority".to_string(), json!("high"));
        extra.insert("thread".to_string(), Value::Null);
        let with_extra = email_state_with_extra(subject.unwrap_or(""), body, sender, clean, &extra);
        assert_eq!(
            Value::Object(with_extra),
            case["state_extra"],
            "email_state extra: {name}"
        );
    }
}

#[test]
fn preset_resolvers_match_the_oracle() {
    let fixture = payload();
    let presets = &fixture["presets"];

    let openrouter = presets["openrouter"].as_array().expect("openrouter cases");
    assert!(openrouter.len() >= 100, "openrouter corpus shrank");
    for case in openrouter {
        let answers = &case["answers"];
        let prefer_free = case["prefer_free"].as_bool();
        let plan = resolve_openrouter_plan(answers, prefer_free);
        assert_eq!(
            serde_json::to_value(&plan).expect("plan"),
            case["plan"],
            "resolve_openrouter_plan({answers}, {prefer_free:?})"
        );
        assert_eq!(
            plan.recommended_model,
            case["model"].as_str().expect("model")
        );
    }

    for case in presets["agy"].as_array().expect("agy cases") {
        let answers = &case["answers"];
        let plan = resolve_agy_model(answers);
        assert_eq!(
            serde_json::to_value(&plan).expect("plan"),
            case["plan"],
            "resolve_agy_model({answers})"
        );
    }

    for case in presets["opencode"].as_array().expect("opencode cases") {
        let answers = &case["answers"];
        let plan = resolve_opencode_model(answers);
        assert_eq!(
            serde_json::to_value(&plan).expect("plan"),
            case["plan"],
            "resolve_opencode_model({answers})"
        );
    }
}

#[test]
fn noul_labels_match_the_oracle() {
    let fixture = payload();
    for case in fixture["noul"].as_array().expect("noul cases") {
        let labels = &case["labels"];
        let labels = if labels.is_null() { None } else { Some(labels) };
        match noul_labels(labels) {
            Ok((false_label, true_label)) => {
                assert_eq!(
                    json!([false_label, true_label]),
                    case["result"],
                    "labels {labels:?}"
                );
            }
            Err(error) => {
                assert_eq!(
                    error.to_string(),
                    case["error"].as_str().expect("error"),
                    "labels {labels:?}"
                );
            }
        }
    }
}

/// A hook that only carries a name and a declared event list, so chain ordering
/// and rejection can be compared with Python's `normalise_hooks`.
struct NamedHook {
    name: &'static str,
    events: &'static [HookEvent],
}

impl Hook for NamedHook {
    fn name(&self) -> &str {
        self.name
    }

    fn events(&self) -> &'static [HookEvent] {
        self.events
    }
}

fn named(name: &str) -> Arc<dyn Hook> {
    // The fixture names are compile-time constants; leak once per case so the
    // `&'static str` the trait returns stays sound.
    let name: &'static str = Box::leak(name.to_string().into_boxed_str());
    static START: [HookEvent; 1] = [HookEvent::PredictStart];
    Arc::new(NamedHook {
        name,
        events: &START,
    })
}

fn names(hooks: &[Arc<dyn Hook>]) -> Vec<String> {
    hooks.iter().map(|hook| hook.name().to_string()).collect()
}

#[test]
fn hook_normalisation_and_compose_match_the_oracle() {
    let fixture = payload();
    let hooks_fixture = &fixture["hooks"];

    for case in hooks_fixture["normalise"]
        .as_array()
        .expect("normalise cases")
    {
        if case["empty_hook"].as_bool().unwrap_or(false) {
            // Python rejects a hook object that implements none of the events.
            static NONE: [HookEvent; 0] = [];
            let empty = Arc::new(NamedHook {
                name: "Empty",
                events: &NONE,
            });
            let error = HookChain::installed(vec![empty]).expect_err("must reject");
            assert!(
                case["error"]
                    .as_str()
                    .expect("error")
                    .contains("on_predict_start"),
                "rejection message must name the events: {error}"
            );
            continue;
        }
        let entries: Vec<Arc<dyn Hook>> = case["hooks"]
            .as_array()
            .expect("hook list")
            .iter()
            .map(|name| named(name.as_str().expect("name")))
            .collect();
        let start = case["start"].as_bool().expect("start");
        let end = case["end"].as_bool().expect("end");
        let start_hook = if start {
            Some(named("_StartAdapter") as Arc<dyn Hook>)
        } else {
            None
        };
        let end_hook = if end {
            Some(named("_EndAdapter") as Arc<dyn Hook>)
        } else {
            None
        };
        match HookChain::installed(entries.clone()) {
            Ok(chain) => {
                let mut combined = chain.hooks().to_vec();
                if let Some(hook) = start_hook {
                    combined.push(hook);
                }
                if let Some(hook) = end_hook {
                    combined.push(hook);
                }
                assert_eq!(
                    names(&combined),
                    case["result"]
                        .as_array()
                        .expect("result")
                        .iter()
                        .map(|name| name.as_str().expect("name").to_string())
                        .collect::<Vec<_>>(),
                    "normalise {case}"
                );
            }
            Err(error) => {
                assert!(
                    case["error"].is_string(),
                    "Rust rejected a case Python accepted: {error}"
                );
            }
        }
    }
    clear_default_hooks();

    for case in hooks_fixture["compose"].as_array().expect("compose cases") {
        let defaults: Vec<Arc<dyn Hook>> = case["defaults"]
            .as_array()
            .expect("defaults")
            .iter()
            .map(|name| named(name.as_str().expect("name")))
            .collect();
        let installed: Vec<Arc<dyn Hook>> = case["installed"]
            .as_array()
            .expect("installed")
            .iter()
            .map(|name| named(name.as_str().expect("name")))
            .collect();
        let per_call: Vec<Arc<dyn Hook>> = case["per_call"]
            .as_array()
            .expect("per_call")
            .iter()
            .map(|name| named(name.as_str().expect("name")))
            .collect();
        let skip = case["skip"].as_bool().expect("skip");
        let mut per_call = per_call;
        if case["start"].as_bool().unwrap_or(false) {
            // `on_predict_start=` is normalised into a `_StartAdapter` and runs
            // after the explicit per-call hooks.
            per_call.push(named("_StartAdapter"));
        }

        set_default_hooks(defaults);
        let chain = HookChain::installed(installed).expect("chain");
        assert_eq!(
            names(&chain.effective(skip, per_call)),
            case["result"]
                .as_array()
                .expect("result")
                .iter()
                .map(|name| name.as_str().expect("name").to_string())
                .collect::<Vec<_>>(),
            "compose {case}"
        );
    }
    clear_default_hooks();
}

#[test]
fn usage_aggregation_matches_the_oracle() {
    let fixture = payload();
    for case in fixture["hooks"]["aggregate_usage"]
        .as_array()
        .expect("usage cases")
    {
        let results = case["results"].as_array().expect("results");
        let usage = aggregate_usage(results);
        assert_eq!(
            serde_json::to_value(usage).expect("usage"),
            case["total"],
            "aggregate_usage({results:?})"
        );
        assert_eq!(
            usage,
            Usage {
                input_tokens: case["total"]["input_tokens"].as_i64().unwrap_or(0),
                output_tokens: case["total"]["output_tokens"].as_i64().unwrap_or(0),
            }
        );
    }
}

#[test]
fn tool_validators_match_the_oracle() {
    let fixture = payload();
    let tools = &fixture["tools"];

    for case in tools["questions"].as_array().expect("question cases") {
        let input = &case["input"];
        match validate_questions(input) {
            Ok(cleaned) => {
                assert_eq!(
                    Value::Object(cleaned),
                    case["cleaned"],
                    "validate_questions({input})"
                );
            }
            Err(error) => {
                assert_eq!(
                    error.code.as_str(),
                    case["error"].as_str().expect("error"),
                    "validate_questions({input})"
                );
            }
        }
    }

    for case in tools["state"].as_array().expect("state cases") {
        let input = &case["input"];
        match validate_state(input) {
            Ok(cleaned) => assert_eq!(
                Value::Object(cleaned),
                case["cleaned"],
                "validate_state({input})"
            ),
            Err(error) => assert_eq!(
                error.code.as_str(),
                case["error"].as_str().expect("error"),
                "validate_state({input})"
            ),
        }
    }

    for case in tools["preset"].as_array().expect("preset cases") {
        let input = &case["input"];
        match validate_preset(input) {
            Ok(preset) => {
                // Python echoes the alias it was given; the Rust API returns the
                // canonical preset, so the fixture's alias is mapped through the
                // same registry.
                let alias = case["result"].as_str().expect("result");
                let expected = rdr_agent::Preset::from_name(alias).expect("known alias");
                assert_eq!(preset, expected, "validate_preset({input})");
                assert_eq!(preset.name(), expected.name());
            }
            Err(error) => assert_eq!(
                error.code.as_str(),
                case["error"].as_str().expect("error"),
                "validate_preset({input})"
            ),
        }
    }

    for case in tools["model"].as_array().expect("model cases") {
        let input = &case["input"];
        let value = if input.is_null() { None } else { Some(input) };
        match rdr_agent::tools::validate_model(value) {
            Ok(model) => assert_eq!(
                model.as_str(),
                case["result"].as_str().expect("result"),
                "validate_model({input})"
            ),
            Err(error) => assert_eq!(
                error.code.as_str(),
                case["error"].as_str().expect("error"),
                "validate_model({input})"
            ),
        }
    }
}

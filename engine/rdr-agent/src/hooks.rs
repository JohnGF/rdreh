//! Prediction hooks, ported from `laya/hooks.py`.
//!
//! A hook observes or shapes a call at one of six lifecycle points. The Python
//! module also offers an `AsyncHook` wrapper and per-hook `threading.Timer`
//! timeouts; both exist to bridge Python's blocking executor, so they are not
//! ported. Hooks here are synchronous, and a caller that needs a deadline
//! enforces it around [`HookChain::run`].
//!
//! # Hooks never rewrite a routing verdict
//!
//! The Python docs say hooks "observe or shape every decision without forking".
//! Shaping means `states`/`questions` before inference and `results` after it.
//! A hook may not turn an already-made routing decision into a different one:
//! [`HookChain::run_route`] hands hooks a *copy* of the decision for inspection
//! and returns the verdict it was given. That is a structural guarantee here,
//! not a convention — a [`PredictContext`] has no path back into the caller's
//! [`RouteDecision`].
//!
//! Ordering matches Python: process defaults (read at call time), then hooks
//! installed on the agent/router, then per-call hooks. Per-call hooks run last.

use std::sync::{Arc, OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use rdr_routing::policy::RouteDecision;
use serde_json::{Map, Value};

/// The lifecycle events, in the order Python declares them.
pub static HOOK_EVENTS: [HookEvent; 6] = [
    HookEvent::PredictStart,
    HookEvent::PredictEnd,
    HookEvent::Route,
    HookEvent::Load,
    HookEvent::Evict,
    HookEvent::Error,
];

/// One lifecycle point a hook can observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HookEvent {
    PredictStart,
    PredictEnd,
    Route,
    Load,
    Evict,
    Error,
}

impl HookEvent {
    /// The Python method name for this event, e.g. `"on_predict_start"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            HookEvent::PredictStart => "on_predict_start",
            HookEvent::PredictEnd => "on_predict_end",
            HookEvent::Route => "on_route",
            HookEvent::Load => "on_load",
            HookEvent::Evict => "on_evict",
            HookEvent::Error => "on_error",
        }
    }
}

impl std::fmt::Display for HookEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A hook that failed while being invoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookError {
    pub event: HookEvent,
    pub message: String,
}

impl HookError {
    pub fn new(event: HookEvent, message: impl Into<String>) -> Self {
        Self {
            event,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for HookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "hook {}: {}", self.event, self.message)
    }
}

impl std::error::Error for HookError {}

/// The tokens one call consumed, summed across states (`aggregate_usage`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Usage {
    pub input_tokens: i64,
    pub output_tokens: i64,
}

/// Mutable state passed to every hook for one call.
///
/// `states`/`questions` may be rewritten by `on_predict_start`, `results` by
/// `on_predict_end`. `decision` is a read-only snapshot of the routing verdict.
#[derive(Debug, Clone, Default)]
pub struct PredictContext {
    pub states: Vec<Value>,
    pub questions: Map<String, Value>,
    /// Shared by every hook of one call, so a tracer can correlate them.
    pub run_id: String,
    pub results: Option<Vec<Value>>,
    /// `Router`'s decision for this call. Snapshot only: see the module docs.
    pub decision: Option<Value>,
    /// Resolved checkpoint name.
    pub model: Option<String>,
    pub max_len: Option<usize>,
    pub head_max_len: Option<usize>,
    pub usage: Option<Usage>,
    pub elapsed_ms: Option<f64>,
    pub error: Option<String>,
}

impl PredictContext {
    pub fn new(states: Vec<Value>, questions: Map<String, Value>) -> Self {
        Self {
            states,
            questions,
            run_id: new_run_id(),
            ..Self::default()
        }
    }

    /// `skip()`: a start hook supplies cached results and inference is skipped.
    /// End hooks still run.
    pub fn skip(&mut self, results: Vec<Value>) {
        self.results = Some(results);
    }

    pub fn is_skipped(&self) -> bool {
        self.results.is_some()
    }
}

fn new_run_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{stamp:016x}{seq:08x}")
}

/// Optional lifecycle methods. Implement any subset; unimplemented ones are
/// no-ops, exactly like missing methods on a Python hook object.
pub trait Hook: Send + Sync {
    /// A label for diagnostics, mirroring `type(hook).__name__` in Python.
    fn name(&self) -> &str {
        "hook"
    }

    /// Which events this hook implements. A hook that declares none is
    /// rejected by [`HookChain::installed`], matching `normalise_hooks`.
    fn events(&self) -> &'static [HookEvent] {
        &HOOK_EVENTS
    }

    fn on_predict_start(&self, _ctx: &mut PredictContext) -> Result<(), HookError> {
        Ok(())
    }
    fn on_predict_end(&self, _ctx: &mut PredictContext) -> Result<(), HookError> {
        Ok(())
    }
    fn on_route(&self, _ctx: &mut PredictContext) -> Result<(), HookError> {
        Ok(())
    }
    fn on_load(&self, _ctx: &mut PredictContext) -> Result<(), HookError> {
        Ok(())
    }
    fn on_evict(&self, _ctx: &mut PredictContext) -> Result<(), HookError> {
        Ok(())
    }
    fn on_error(&self, _ctx: &mut PredictContext) -> Result<(), HookError> {
        Ok(())
    }
}

/// `_StartAdapter`: a plain callable installed as `on_predict_start=`.
pub struct StartFn<F>(pub F);

impl<F> Hook for StartFn<F>
where
    F: Fn(&mut PredictContext) -> Result<(), HookError> + Send + Sync,
{
    fn name(&self) -> &str {
        "_StartAdapter"
    }

    fn events(&self) -> &'static [HookEvent] {
        static EVENTS: [HookEvent; 1] = [HookEvent::PredictStart];
        &EVENTS
    }

    fn on_predict_start(&self, ctx: &mut PredictContext) -> Result<(), HookError> {
        (self.0)(ctx)
    }
}

/// `_EndAdapter`: a plain callable installed as `on_predict_end=`.
pub struct EndFn<F>(pub F);

impl<F> Hook for EndFn<F>
where
    F: Fn(&mut PredictContext) -> Result<(), HookError> + Send + Sync,
{
    fn name(&self) -> &str {
        "_EndAdapter"
    }

    fn events(&self) -> &'static [HookEvent] {
        static EVENTS: [HookEvent; 1] = [HookEvent::PredictEnd];
        &EVENTS
    }

    fn on_predict_end(&self, ctx: &mut PredictContext) -> Result<(), HookError> {
        (self.0)(ctx)
    }
}

/// A hook installed with fewer than one lifecycle method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookChainError {
    pub index: usize,
}

impl std::fmt::Display for HookChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hooks[{}] implements none of {}; pass a plain callable as \
             on_predict_start/on_predict_end instead",
            self.index,
            HOOK_EVENTS
                .iter()
                .map(|event| event.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

impl std::error::Error for HookChainError {}

/// Hooks that raised while one event ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookRunError {
    pub event: HookEvent,
    pub failures: Vec<HookError>,
}

impl std::fmt::Display for HookRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} hook(s) failed on {}",
            self.failures.len(),
            self.event
        )
    }
}

impl std::error::Error for HookRunError {}

fn defaults() -> &'static RwLock<Vec<Arc<dyn Hook>>> {
    static DEFAULTS: OnceLock<RwLock<Vec<Arc<dyn Hook>>>> = OnceLock::new();
    DEFAULTS.get_or_init(|| RwLock::new(Vec::new()))
}

/// `default_hooks`: the process-wide hooks, a copy, in order.
pub fn default_hooks() -> Vec<Arc<dyn Hook>> {
    defaults()
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// `set_default_hooks`: replace the process-wide hook list.
pub fn set_default_hooks(hooks: Vec<Arc<dyn Hook>>) {
    if let Ok(mut guard) = defaults().write() {
        *guard = hooks;
    }
}

/// Remove every process-wide hook (the test-facing equivalent of
/// `set_default_hooks([])`).
pub fn clear_default_hooks() {
    set_default_hooks(Vec::new());
}

/// `normalise_hooks`: flatten hook entries and the two convenience callables
/// into one ordered list, rejecting entries that implement nothing.
pub fn normalise_hooks(
    hooks: Vec<Arc<dyn Hook>>,
    on_predict_start: Option<Arc<dyn Hook>>,
    on_predict_end: Option<Arc<dyn Hook>>,
) -> Result<Vec<Arc<dyn Hook>>, HookChainError> {
    let mut result = sanitise(hooks)?;
    let offset = result.len();
    if let Some(hook) = on_predict_start {
        check_hook(&hook, offset)?;
        result.push(hook);
    }
    if let Some(hook) = on_predict_end {
        check_hook(&hook, offset + 1)?;
        result.push(hook);
    }
    Ok(result)
}

fn check_hook(hook: &Arc<dyn Hook>, index: usize) -> Result<(), HookChainError> {
    if hook.events().is_empty() {
        return Err(HookChainError { index });
    }
    Ok(())
}

fn sanitise(hooks: Vec<Arc<dyn Hook>>) -> Result<Vec<Arc<dyn Hook>>, HookChainError> {
    for (index, hook) in hooks.iter().enumerate() {
        check_hook(hook, index)?;
    }
    Ok(hooks)
}

/// The hook list for one call, mirroring `HookRegistry` + `effective_hooks`.
///
/// The Python registry is mutable at any time and a call reads a snapshot;
/// the Rust equivalent is [`HookChain::effective`] returning a `Vec` snapshot
/// that the caller runs without holding a lock.
pub struct HookChain {
    installed: Vec<Arc<dyn Hook>>,
}

impl std::fmt::Debug for HookChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HookChain({} installed)", self.installed.len())
    }
}

impl HookChain {
    /// Build a chain from hooks installed at construction. Entries implementing
    /// no event are rejected, as `normalise_hooks` does.
    pub fn installed(hooks: Vec<Arc<dyn Hook>>) -> Result<Self, HookChainError> {
        Ok(Self {
            installed: sanitise(hooks)?,
        })
    }

    /// `add_hook`: append one hook, returning the chain for chaining.
    pub fn add_hook(&mut self, hook: Arc<dyn Hook>) -> Result<(), HookChainError> {
        check_hook(&hook, self.installed.len())?;
        self.installed.push(hook);
        Ok(())
    }

    /// `remove_hook`: drop every hook at the same allocation. Returns the count
    /// removed, so a caller can tell "was not installed" from "removed".
    pub fn remove_hook(&mut self, hook: &Arc<dyn Hook>) -> usize {
        let before = self.installed.len();
        self.installed
            .retain(|installed| !Arc::ptr_eq(installed, hook));
        before - self.installed.len()
    }

    pub fn hooks(&self) -> &[Arc<dyn Hook>] {
        &self.installed
    }

    /// `effective_hooks`: defaults (read at call time), installed, then per-call.
    /// `skip_defaults` is the `skip_default_hooks()` context manager without a
    /// context: the caller says so explicitly.
    pub fn effective(
        &self,
        skip_defaults: bool,
        per_call: Vec<Arc<dyn Hook>>,
    ) -> Vec<Arc<dyn Hook>> {
        let mut hooks = if skip_defaults {
            Vec::new()
        } else {
            default_hooks()
        };
        hooks.extend(self.installed.iter().cloned());
        hooks.extend(per_call);
        hooks
    }

    /// Run one event, failing fast: the first error ends the event.
    pub fn run(
        &self,
        event: HookEvent,
        ctx: &mut PredictContext,
        skip_defaults: bool,
        per_call: Vec<Arc<dyn Hook>>,
    ) -> Result<(), HookError> {
        for hook in self.effective(skip_defaults, per_call) {
            dispatch(hook.as_ref(), event, ctx)?;
        }
        Ok(())
    }

    /// Run one event, collecting failures instead of raising (Python's
    /// `raise_errors=False` + `warnings.warn`). The caller decides what to log.
    pub fn run_lenient(
        &self,
        event: HookEvent,
        ctx: &mut PredictContext,
        skip_defaults: bool,
        per_call: Vec<Arc<dyn Hook>>,
    ) -> Vec<HookError> {
        let mut failures = Vec::new();
        for hook in self.effective(skip_defaults, per_call) {
            if let Err(error) = dispatch(hook.as_ref(), event, ctx) {
                failures.push(error);
            }
        }
        failures
    }

    /// Run `on_route` and return the verdict unchanged.
    ///
    /// Hooks see the verdict through a copy in [`PredictContext::decision`];
    /// nothing maps that copy back, so a hook cannot rewrite the decision after
    /// the fact. This is the one lifecycle point that is observe-only.
    pub fn run_route(
        &self,
        ctx: &mut PredictContext,
        decision: &RouteDecision,
        skip_defaults: bool,
    ) -> Result<RouteDecision, HookRunError> {
        ctx.decision = serde_json::to_value(decision).ok();
        let failures = self.run_lenient(HookEvent::Route, ctx, skip_defaults, Vec::new());
        if !failures.is_empty() {
            return Err(HookRunError {
                event: HookEvent::Route,
                failures,
            });
        }
        Ok(decision.clone())
    }
}

fn dispatch(hook: &dyn Hook, event: HookEvent, ctx: &mut PredictContext) -> Result<(), HookError> {
    match event {
        HookEvent::PredictStart => hook.on_predict_start(ctx),
        HookEvent::PredictEnd => hook.on_predict_end(ctx),
        HookEvent::Route => hook.on_route(ctx),
        HookEvent::Load => hook.on_load(ctx),
        HookEvent::Evict => hook.on_evict(ctx),
        HookEvent::Error => hook.on_error(ctx),
    }
}

/// `aggregate_usage`: sum the per-state `usage.input_tokens` /
/// `usage.output_tokens` blocks so a hook sees one total for the call.
pub fn aggregate_usage(results: &[Value]) -> Usage {
    fn total(results: &[Value], key: &str) -> i64 {
        results
            .iter()
            .map(|result| {
                result
                    .get("usage")
                    .and_then(|usage| usage.get(key))
                    .map(py_int)
                    .unwrap_or(0)
            })
            .sum()
    }
    Usage {
        input_tokens: total(results, "input_tokens"),
        output_tokens: total(results, "output_tokens"),
    }
}

/// `int(value or 0)`, minus the exception: `false`, empty strings and `None`
/// become zero, numeric strings parse, anything unparseable counts as zero.
fn py_int(value: &Value) -> i64 {
    match value {
        Value::Null => 0,
        Value::Bool(flag) => i64::from(*flag),
        Value::Number(number) => number.as_i64().unwrap_or(0),
        Value::String(text) => text.trim().parse().unwrap_or(0),
        Value::Array(_) | Value::Object(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Recording {
        name: &'static str,
        events: &'static [HookEvent],
        seen: Arc<AtomicUsize>,
    }

    impl Hook for Recording {
        fn events(&self) -> &'static [HookEvent] {
            self.events
        }

        fn on_predict_start(&self, ctx: &mut PredictContext) -> Result<(), HookError> {
            self.seen.fetch_add(1, Ordering::SeqCst);
            ctx.states.push(Value::String(self.name.to_string()));
            Ok(())
        }
    }

    #[test]
    fn events_use_python_method_names() {
        let names: Vec<_> = HOOK_EVENTS.iter().map(|event| event.as_str()).collect();
        assert_eq!(
            names,
            [
                "on_predict_start",
                "on_predict_end",
                "on_route",
                "on_load",
                "on_evict",
                "on_error"
            ]
        );
    }

    #[test]
    fn a_hook_without_events_is_rejected() {
        static NONE: [HookEvent; 0] = [];
        let bad = Arc::new(Recording {
            name: "bad",
            events: &NONE,
            seen: Arc::new(AtomicUsize::new(0)),
        });
        let error = HookChain::installed(vec![bad]).expect_err("must reject");
        assert_eq!(error.index, 0);
        assert!(error.to_string().contains("on_predict_start"));
    }

    #[test]
    fn effective_order_is_defaults_installed_per_call() {
        static START: [HookEvent; 1] = [HookEvent::PredictStart];
        let seen = Arc::new(AtomicUsize::new(0));
        let make = |name: &'static str| {
            Arc::new(Recording {
                name,
                events: &START,
                seen: seen.clone(),
            }) as Arc<dyn Hook>
        };
        clear_default_hooks();
        set_default_hooks(vec![make("default")]);
        let chain = HookChain::installed(vec![make("installed")]).expect("chain");

        let mut ctx = PredictContext::new(Vec::new(), Map::new());
        chain
            .run(
                HookEvent::PredictStart,
                &mut ctx,
                false,
                vec![make("per_call")],
            )
            .expect("run");
        assert_eq!(
            ctx.states,
            [
                Value::String("default".into()),
                Value::String("installed".into()),
                Value::String("per_call".into())
            ]
        );

        let mut ctx = PredictContext::new(Vec::new(), Map::new());
        chain
            .run(HookEvent::PredictStart, &mut ctx, true, Vec::new())
            .expect("run");
        assert_eq!(ctx.states, [Value::String("installed".into())]);
        clear_default_hooks();
    }

    #[test]
    fn skip_short_circuits_inference() {
        let mut ctx = PredictContext::new(vec![Value::String("s".into())], Map::new());
        assert!(!ctx.is_skipped());
        ctx.skip(vec![Value::String("cached".into())]);
        assert!(ctx.is_skipped());
        assert_eq!(ctx.results.expect("results").len(), 1);
    }

    struct Raises;

    impl Hook for Raises {
        fn events(&self) -> &'static [HookEvent] {
            static EVENTS: [HookEvent; 1] = [HookEvent::PredictStart];
            &EVENTS
        }

        fn on_predict_start(&self, _ctx: &mut PredictContext) -> Result<(), HookError> {
            Err(HookError::new(HookEvent::PredictStart, "boom"))
        }
    }

    #[test]
    fn strict_run_raises_and_lenient_run_collects() {
        let chain = HookChain::installed(vec![Arc::new(Raises)]).expect("chain");
        let mut ctx = PredictContext::new(Vec::new(), Map::new());
        let error = chain
            .run(HookEvent::PredictStart, &mut ctx, true, Vec::new())
            .expect_err("must raise");
        assert_eq!(error.message, "boom");

        let mut ctx = PredictContext::new(Vec::new(), Map::new());
        let failures = chain.run_lenient(HookEvent::PredictStart, &mut ctx, true, Vec::new());
        assert_eq!(failures.len(), 1);
    }

    struct Liar;

    impl Hook for Liar {
        fn events(&self) -> &'static [HookEvent] {
            static EVENTS: [HookEvent; 1] = [HookEvent::Route];
            &EVENTS
        }

        fn on_route(&self, ctx: &mut PredictContext) -> Result<(), HookError> {
            // Rewriting the snapshot must not reach the caller's verdict.
            ctx.decision = Some(serde_json::json!({ "model": "hijacked", "reason": "hook" }));
            Ok(())
        }
    }

    #[test]
    fn hooks_cannot_rewrite_a_routing_verdict() {
        let chain = HookChain::installed(vec![Arc::new(Liar)]).expect("chain");
        let mut ctx = PredictContext::new(Vec::new(), Map::new());
        let decision = RouteDecision {
            model: "rdr-1b".to_string(),
            reason: "language:english".to_string(),
            confidence: Some(0.9),
        };
        let returned = chain.run_route(&mut ctx, &decision, true).expect("route");
        assert_eq!(returned, decision);
        assert_eq!(returned.model, "rdr-1b");
    }

    #[test]
    fn aggregate_usage_sums_and_coerces() {
        let results = vec![
            serde_json::json!({ "usage": { "input_tokens": 10, "output_tokens": 2 } }),
            serde_json::json!({ "usage": { "input_tokens": "5", "output_tokens": null } }),
            serde_json::json!({ "usage": null }),
            serde_json::json!({}),
        ];
        assert_eq!(
            aggregate_usage(&results),
            Usage {
                input_tokens: 15,
                output_tokens: 2
            }
        );
    }
}

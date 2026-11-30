//! The mock upstream. The first path segment names the provider host, so a router
//! can be pointed at it while keeping real provider paths.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{Response, StatusCode};
use axum::routing::post;
use futures_util::stream;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PRIMARY: &str = "api.mistral.ai";
pub const FALLBACK: &str = "api.groq.com";
pub const PRIMARY_TEXT: &str = "primary answer END";
pub const FALLBACK_TEXT: &str = "fallback answer END";

/// What the primary does. The fallback always answers normally.
#[derive(Clone)]
pub enum Primary {
    Status { code: u16, body: &'static str, retry_after: Option<u64> },
    /// Sends part of an answer, then drops the connection without `[DONE]`.
    CutMidStream,
    /// Streams for a while first, so a router has already passed text to the client.
    CutLateInStream,
    /// Finishes normally but never closes the connection.
    HoldOpenAfterDone,
    /// Accepts the request and never sends a byte.
    Stall,
    /// Answers with its reasoning wrapped in `<thought>` tags.
    ThoughtTags,
    /// Answers 422 if the body holds a field Mistral refuses.
    StrictSchema,
    /// Answers 429 with `Retry-After` until `until`, then works normally.
    OutageUntil(Instant),
}

/// One answered request, as the provider would bill it.
#[derive(Clone, Debug, PartialEq)]
pub struct Billed {
    pub host: String,
    pub session: String,
    pub input_tokens: u64,
    pub cached_tokens: u64,
}

pub struct Mock {
    inner: Mutex<(Primary, HashMap<String, u32>)>,
    cache: Mutex<CacheSim>,
    billed: Mutex<Vec<Billed>>,
    quotas: Mutex<Option<Quotas>>,
}

/// Per-host request limits over a rolling minute, for the swarm runs. All models
/// on a host share its limit, as OpenRouter's free models do.
#[derive(Default)]
pub struct Quotas {
    pub per_minute: HashMap<String, usize>,
    served: HashMap<String, VecDeque<Instant>>,
    /// This host refuses everything from this time on.
    pub dead: Option<(String, Instant)>,
    pub refused: u64,
}

impl Quotas {
    pub fn new(per_minute: &[(&str, usize)], dead: Option<(&str, Instant)>) -> Self {
        Self {
            per_minute: per_minute.iter().map(|(h, n)| (h.to_string(), *n)).collect(),
            dead: dead.map(|(h, at)| (h.to_string(), at)),
            ..Self::default()
        }
    }

    /// Takes a slot, or returns the seconds until one frees.
    fn take(&mut self, host: &str, now: Instant) -> Result<(), u64> {
        if self.dead.as_ref().is_some_and(|(h, at)| h == host && now >= *at) {
            self.refused += 1;
            return Err(60);
        }
        let limit = self.per_minute.get(host).copied().unwrap_or(usize::MAX);
        let served = self.served.entry(host.to_string()).or_default();
        while served.front().is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60)) {
            served.pop_front();
        }
        if served.len() >= limit {
            self.refused += 1;
            let wait = Duration::from_secs(60).saturating_sub(now.duration_since(served[0]));
            return Err(wait.as_secs().max(1));
        }
        served.push_back(now);
        Ok(())
    }
}

/// A provider prompt cache: a request reuses the longest message prefix that host
/// has already seen. It compares role and text, as the tokens a provider caches do.
#[derive(Default)]
pub struct CacheSim {
    prefixes: HashMap<String, Vec<Vec<(String, String)>>>,
}

fn tokens(text: &str) -> u64 {
    text.len() as u64 / 4
}

impl CacheSim {
    /// Returns the input and cached token counts, then remembers this prompt.
    pub fn serve(&mut self, host: &str, messages: Vec<(String, String)>) -> (u64, u64) {
        let seen = self.prefixes.entry(host.to_string()).or_default();
        let shared = seen
            .iter()
            .map(|p| p.iter().zip(&messages).take_while(|(a, b)| a == b).count())
            .max()
            .unwrap_or(0);
        let input = messages.iter().map(|m| tokens(&m.1)).sum();
        let cached = messages[..shared].iter().map(|m| tokens(&m.1)).sum();
        seen.push(messages);
        (input, cached)
    }
}

fn message_text(message: &Value) -> (String, String) {
    let role = message["role"].as_str().unwrap_or_default().to_string();
    let text = match &message["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
        _ => String::new(),
    };
    (role, text)
}

impl Mock {
    pub fn reset(&self, primary: Primary) {
        *self.inner.lock().unwrap() = (primary, HashMap::new());
        *self.cache.lock().unwrap() = CacheSim::default();
        *self.quotas.lock().unwrap() = None;
        self.billed.lock().unwrap().clear();
    }

    pub fn set_quotas(&self, quotas: Quotas) {
        *self.quotas.lock().unwrap() = Some(quotas);
    }

    pub fn refused(&self) -> u64 {
        self.quotas.lock().unwrap().as_ref().map_or(0, |q| q.refused)
    }

    pub fn set_primary(&self, primary: Primary) {
        self.inner.lock().unwrap().0 = primary;
    }

    pub fn billed(&self) -> Vec<Billed> {
        self.billed.lock().unwrap().clone()
    }

    /// Bills one answered request and returns its usage.
    fn bill(&self, host: &str, body: &Value) -> (u64, u64) {
        let messages: Vec<(String, String)> = body["messages"].as_array().into_iter().flatten().map(message_text).collect();
        let session = messages.iter().find(|m| m.0 == "system").map(|m| m.1.chars().take(16).collect()).unwrap_or_default();
        // Caches are per model, so a model is its own backend even on a shared host.
        let backend = format!("{host}/{}", body["model"].as_str().unwrap_or_default());
        let (input_tokens, cached_tokens) = self.cache.lock().unwrap().serve(&backend, messages);
        self.billed.lock().unwrap().push(Billed { host: backend, session, input_tokens, cached_tokens });
        (input_tokens, cached_tokens)
    }

    pub fn hits(&self, host: &str) -> u32 {
        self.inner.lock().unwrap().1.get(host).copied().unwrap_or(0)
    }
}

pub async fn spawn(port: u16) -> Arc<Mock> {
    let state = Arc::new(Mock {
        inner: Mutex::new((Primary::Stall, HashMap::new())),
        cache: Mutex::default(),
        billed: Mutex::default(),
        quotas: Mutex::default(),
    });
    let app = Router::new().route("/{*path}", post(handle)).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.expect("mock port is taken");
    tokio::spawn(async move { axum::serve(listener, app).await });
    state
}

fn chunk(delta: Value, finish: Option<&str>) -> Bytes {
    let v = json!({
        "id": "cmpl-bench", "object": "chat.completion.chunk", "created": 1, "model": "bench",
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
    });
    Bytes::from(format!("data: {v}\n\n"))
}

fn sse(body: Body) -> Response<Body> {
    Response::builder().header("content-type", "text/event-stream").body(body).unwrap()
}

/// A full answer, as SSE or as one JSON body according to the request.
fn answer(text: &str, streaming: bool, (input, cached): (u64, u64)) -> Response<Body> {
    if !streaming {
        let v = json!({
            "id": "cmpl-bench", "object": "chat.completion", "created": 1, "model": "bench",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": text }, "finish_reason": "stop" }],
            "usage": usage(input, cached),
            // Real Groq responses carry these, and LiteLLM's Groq client reads them.
            "service_tier": "on_demand",
            "system_fingerprint": "fp_bench"
        });
        return Response::builder().header("content-type", "application/json").body(Body::from(v.to_string())).unwrap();
    }
    sse(Body::from_stream(stream::iter(answer_chunks(text, (input, cached)).into_iter().map(Ok::<_, Infallible>))))
}

fn usage(input: u64, cached: u64) -> Value {
    json!({
        "prompt_tokens": input,
        "completion_tokens": 3,
        "total_tokens": input + 3,
        "prompt_tokens_details": { "cached_tokens": cached }
    })
}

fn answer_chunks(text: &str, (input, cached): (u64, u64)) -> Vec<Bytes> {
    let last = json!({
        "id": "cmpl-bench", "object": "chat.completion.chunk", "created": 1, "model": "bench",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
        "usage": usage(input, cached)
    });
    vec![
        chunk(json!({ "role": "assistant", "content": text }), None),
        Bytes::from(format!("data: {last}\n\n")),
        Bytes::from_static(b"data: [DONE]\n\n"),
    ]
}

fn refuses_field(body: &Value) -> bool {
    body.get("store").is_some()
        || body.get("reasoning_effort").is_some()
        || body["messages"].as_array().is_some_and(|m| m.iter().any(|m| m.get("cache_control").is_some()))
}

/// Time a provider takes to answer in a swarm run, so requests really overlap.
const SWARM_LATENCY: Duration = Duration::from_millis(300);

fn rate_limited(wait: u64) -> Response<Body> {
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header("content-type", "application/json")
        .header("retry-after", wait.to_string())
        .body(Body::from(r#"{"error":{"message":"Rate limit exceeded","type":"rate_limit_error","code":429}}"#))
        .unwrap()
}

async fn handle(State(state): State<Arc<Mock>>, Path(path): Path<String>, body: Bytes) -> Response<Body> {
    let host = path.split('/').next().unwrap_or_default().to_string();
    let primary = {
        let mut inner = state.inner.lock().unwrap();
        *inner.1.entry(host.clone()).or_default() += 1;
        inner.0.clone()
    };
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let streaming = body["stream"].as_bool().unwrap_or(false);
    let quota = state.quotas.lock().unwrap().as_mut().map(|q| q.take(&host, Instant::now()));
    match quota {
        Some(Err(wait)) => return rate_limited(wait),
        Some(Ok(())) => {
            tokio::time::sleep(SWARM_LATENCY).await;
            let used = state.bill(&host, &body);
            return answer(PRIMARY_TEXT, streaming, used);
        }
        None => {}
    }
    if host != PRIMARY {
        let used = state.bill(&host, &body);
        return answer(FALLBACK_TEXT, streaming, used);
    }
    match primary {
        Primary::Status { code, body, retry_after } => {
            let mut r = Response::builder()
                .status(StatusCode::from_u16(code).unwrap())
                .header("content-type", "application/json");
            if let Some(secs) = retry_after {
                r = r.header("retry-after", secs.to_string());
            }
            r.body(Body::from(body)).unwrap()
        }
        Primary::CutMidStream => {
            let first = chunk(json!({ "role": "assistant", "content": "primary ans" }), None);
            let parts = stream::iter([Ok(first), Err(std::io::Error::other("connection cut"))]);
            sse(Body::from_stream(parts))
        }
        Primary::CutLateInStream => {
            let parts = stream::unfold(0, |i| async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                match i {
                    0..6 => Some((Ok(chunk(json!({ "role": "assistant", "content": format!("part{i} ") }), None)), i + 1)),
                    6 => Some((Err(std::io::Error::other("connection cut")), i + 1)),
                    _ => None,
                }
            });
            sse(Body::from_stream(parts))
        }
        Primary::HoldOpenAfterDone => {
            let finished = stream::iter(answer_chunks(PRIMARY_TEXT, (5, 0)).into_iter().map(Ok::<_, Infallible>));
            let forever = futures_util::StreamExt::chain(
                finished,
                stream::once(async {
                    std::future::pending::<()>().await;
                    Ok(Bytes::new())
                }),
            );
            sse(Body::from_stream(forever))
        }
        Primary::Stall => {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            answer(PRIMARY_TEXT, streaming, (5, 0))
        }
        Primary::ThoughtTags => answer(&format!("<thought>private reasoning</thought>{PRIMARY_TEXT}"), streaming, (5, 0)),
        Primary::StrictSchema if refuses_field(&body) => Response::builder()
            .status(StatusCode::UNPROCESSABLE_ENTITY)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"object":"error","message":"Extra inputs are not permitted","type":"invalid_request_error"}"#))
            .unwrap(),
        Primary::StrictSchema => {
            let used = state.bill(&host, &body);
            answer(PRIMARY_TEXT, streaming, used)
        }
        Primary::OutageUntil(until) => {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let used = state.bill(&host, &body);
                return answer(PRIMARY_TEXT, streaming, used);
            }
            rate_limited(left.as_secs().max(1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs(parts: &[&str]) -> Vec<(String, String)> {
        parts.iter().map(|p| ("user".to_string(), p.to_string())).collect()
    }

    #[test]
    fn a_growing_conversation_reuses_its_prefix_on_the_same_host() {
        let mut sim = CacheSim::default();
        assert_eq!(sim.serve("a", msgs(&["aaaa", "bbbb"])), (2, 0));
        assert_eq!(sim.serve("a", msgs(&["aaaa", "bbbb", "cccc"])), (3, 2));
    }

    #[test]
    fn a_quota_refuses_when_full_and_frees_after_a_minute() {
        let start = Instant::now();
        let mut q = Quotas::new(&[("a", 1)], None);
        assert_eq!(q.take("a", start), Ok(()));
        assert_eq!(q.take("a", start + Duration::from_secs(20)), Err(40));
        assert_eq!(q.take("a", start + Duration::from_secs(60)), Ok(()));
        assert_eq!(q.take("unlimited", start), Ok(()));
        assert_eq!(q.refused, 1);
    }

    #[test]
    fn a_dead_host_refuses_from_its_time_on() {
        let start = Instant::now();
        let mut q = Quotas::new(&[], Some(("a", start + Duration::from_secs(5))));
        assert_eq!(q.take("a", start), Ok(()));
        assert_eq!(q.take("a", start + Duration::from_secs(5)), Err(60));
    }

    #[test]
    fn another_host_starts_cold() {
        let mut sim = CacheSim::default();
        sim.serve("a", msgs(&["aaaa", "bbbb"]));
        assert_eq!(sim.serve("b", msgs(&["aaaa", "bbbb"])), (2, 0));
    }

    #[test]
    fn an_edited_message_breaks_the_prefix_from_that_point() {
        let mut sim = CacheSim::default();
        sim.serve("a", msgs(&["aaaa", "bbbb", "cccc"]));
        assert_eq!(sim.serve("a", msgs(&["aaaa", "XXXX", "cccc"])), (3, 1));
    }
}

//! Replays real proxy incidents from `tests/fixtures/incidents/` (see its README).

use axum::http::{HeaderMap, StatusCode};
use axum::body::Bytes;
use futures_util::StreamExt;
use rdr_gateway::{classify_backend_error, ManagedStream, ResponseCache};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

fn incidents() -> Vec<(String, Value)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/incidents");
    let mut out: Vec<_> = std::fs::read_dir(&dir)
        .expect("incidents dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            let v: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            (p.file_name().unwrap().to_string_lossy().into_owned(), v)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(!out.is_empty(), "no incident fixtures in {}", dir.display());
    out
}

fn backend_error(v: &Value) -> Result<(), String> {
    let status = StatusCode::from_u16(v["status"].as_u64().unwrap() as u16).unwrap();
    let got = classify_backend_error(status, &HeaderMap::new(), v["body"].as_str().unwrap()).name();
    let want = v["expect"].as_str().unwrap();
    (got == want).then_some(()).ok_or(format!("classified {got}, expected {want}"))
}

async fn stream(v: &Value) -> Result<(), String> {
    let chunks: Vec<Result<Bytes, std::io::Error>> = v["chunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| Ok(Bytes::from(c.as_str().unwrap().to_string())))
        .collect();
    let n = chunks.len();
    let tail = if v["hold_open"].as_bool().unwrap_or(false) {
        futures_util::stream::pending().boxed()
    } else {
        futures_util::stream::empty().boxed()
    };
    let inner = futures_util::stream::iter(chunks).chain(tail);
    let cache = Arc::new(ResponseCache::new(8, 60));
    let meta = Some((cache.clone(), "k".to_string(), "m".to_string(), "p".to_string(), "t".to_string()));
    let mut s = ManagedStream::new(inner, "trc_incident".into(), "incident".into(), None, 60, meta);
    for _ in 0..n {
        s.next().await.ok_or("stream ended early")?.map_err(|e| e.to_string())?;
    }
    drop(s); // the client hangs up
    let got = if cache.get("k").is_some() { "completed" } else { "aborted" };
    let want = v["expect"].as_str().unwrap();
    (got == want).then_some(()).ok_or(format!("stream {got}, expected {want}"))
}

#[tokio::test]
async fn incidents_replay() {
    let mut failures = Vec::new();
    for (name, v) in incidents() {
        let result = match v["kind"].as_str() {
            Some("backend_error") => backend_error(&v),
            Some("stream") => stream(&v).await,
            other => Err(format!("unknown kind {other:?}")),
        };
        if let Err(why) = result {
            failures.push(format!("{name}: {why}  ({})", v["summary"].as_str().unwrap_or("")));
        }
    }
    assert!(failures.is_empty(), "incident regressions:\n{}", failures.join("\n"));
}

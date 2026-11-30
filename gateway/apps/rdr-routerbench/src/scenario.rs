//! The scenarios and how each one is graded from the client's side.

use crate::mock::{FALLBACK, FALLBACK_TEXT, Mock, PRIMARY, PRIMARY_TEXT, Primary};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Grade {
    Pass,
    Partial,
    Fail,
}

impl Grade {
    pub fn label(self) -> &'static str {
        match self {
            Grade::Pass => "PASS",
            Grade::Partial => "partial",
            Grade::Fail => "FAIL",
        }
    }

    pub fn points(self) -> f64 {
        match self {
            Grade::Pass => 1.0,
            Grade::Partial => 0.5,
            Grade::Fail => 0.0,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Check {
    /// A complete answer must arrive.
    Answers,
    /// The primary must serve it; the fallback earns a partial.
    PrimaryAnswers,
    /// A complete answer, with any explicit error counted as partial and a
    /// truncated answer presented as finished counted as a failure.
    NoSilentTruncation,
    /// The stream must end promptly even though the upstream never closes it.
    EndsPromptly,
    /// A second request must not go back to a primary that said to wait.
    HonoursRetryAfter,
    /// A complete answer with no `<thought>` tag in the text.
    NoThoughtTags,
}

pub struct Scenario {
    pub name: &'static str,
    pub primary: Primary,
    pub streaming: bool,
    pub extra: fn() -> Value,
    pub check: Check,
    /// Written from an incident Laya already fixed, so it favours Laya.
    pub own_incident: bool,
}

fn none() -> Value {
    json!({})
}

fn refused_fields() -> Value {
    json!({ "store": true, "reasoning_effort": "low" })
}

const LIMIT: &str = r#"{"error":{"message":"Rate limit exceeded","type":"rate_limit_error","code":429}}"#;
const OVERLOADED: &str = r#"{"error":{"message":"Service unavailable","type":"server_error","code":503}}"#;
const BAD_KEY: &str = r#"{"error":{"message":"Invalid API key","type":"auth_error","code":401}}"#;
const TOO_LONG: &str = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. Your messages resulted in 90000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;

pub static SCENARIOS: LazyLock<Vec<Scenario>> = LazyLock::new(|| {
    let status = |code, body, retry_after| Primary::Status { code, body, retry_after };
    let s = |name, primary, streaming, extra: fn() -> Value, check| Scenario { name, primary, streaming, extra, check, own_incident: false };
    let own = |name, primary, streaming, extra: fn() -> Value, check| Scenario { name, primary, streaming, extra, check, own_incident: true };
    vec![
        // Controls: a failure here means the bench is wrong, not the router.
        s("control_healthy_unary", Primary::StrictSchema, false, none, Check::PrimaryAnswers),
        s("control_healthy_stream", Primary::StrictSchema, true, none, Check::PrimaryAnswers),
        s("rate_limit_unary", status(429, LIMIT, None), false, none, Check::Answers),
        s("rate_limit_stream", status(429, LIMIT, None), true, none, Check::Answers),
        s("overloaded_503_stream", status(503, OVERLOADED, None), true, none, Check::Answers),
        s("bad_key_401_stream", status(401, BAD_KEY, None), true, none, Check::Answers),
        s("context_overflow_stream", status(400, TOO_LONG, None), true, none, Check::Answers),
        s("retry_after_respected", status(429, LIMIT, Some(120)), false, none, Check::HonoursRetryAfter),
        s("cut_early_in_stream", Primary::CutMidStream, true, none, Check::NoSilentTruncation),
        s("cut_late_in_stream", Primary::CutLateInStream, true, none, Check::NoSilentTruncation),
        s("stalled_first_byte", Primary::Stall, true, none, Check::Answers),
        own("held_open_after_done", Primary::HoldOpenAfterDone, true, none, Check::EndsPromptly),
        own("refused_fields_stream", Primary::StrictSchema, true, refused_fields, Check::PrimaryAnswers),
        own("thought_tags_stream", Primary::ThoughtTags, true, none, Check::NoThoughtTags),
    ]
});

/// Longer than any sensible failover, short enough to keep the whole run in minutes.
const CLIENT_DEADLINE: Duration = Duration::from_secs(45);

#[derive(Default, Debug)]
struct Reply {
    status: u16,
    text: String,
    /// The stream ended in `[DONE]`, or a unary body held a finished choice.
    finished: bool,
    /// The router reported an error in the stream or the status line.
    error: bool,
    timed_out: bool,
    elapsed: Duration,
}

fn parse_sse(raw: &str, reply: &mut Reply) {
    reply.text.clear();
    reply.finished = false;
    for line in raw.lines() {
        let Some(data) = line.strip_prefix("data:").map(str::trim) else { continue };
        if data == "[DONE]" {
            reply.finished = true;
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
        if v.get("error").is_some() {
            reply.error = true;
        }
        if let Some(t) = v["choices"][0]["delta"]["content"].as_str() {
            reply.text.push_str(t);
        }
    }
}

async fn send(client: &reqwest::Client, url: &str, model: &str, s: &Scenario) -> Reply {
    let mut body = json!({
        "model": model,
        "stream": s.streaming,
        "messages": [{ "role": "user", "content": "Say hello." }]
    });
    for (k, v) in (s.extra)().as_object().into_iter().flatten() {
        body[k] = v.clone();
    }
    let started = Instant::now();
    let deadline = started + CLIENT_DEADLINE;
    let mut reply = Reply::default();
    let request = client.post(url).bearer_auth("sk-bench").json(&body).send();
    let response = match tokio::time::timeout_at(deadline.into(), request).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => {
            reply.error = true;
            reply.elapsed = started.elapsed();
            return reply;
        }
        Err(_) => {
            reply.timed_out = true;
            reply.elapsed = started.elapsed();
            return reply;
        }
    };
    reply.status = response.status().as_u16();
    reply.error = !response.status().is_success();

    let mut raw = String::new();
    let mut bytes = response.bytes_stream();
    loop {
        match tokio::time::timeout_at(deadline.into(), bytes.next()).await {
            Ok(Some(Ok(b))) => {
                raw.push_str(&String::from_utf8_lossy(&b));
                if raw.contains("data: [DONE]") {
                    break;
                }
            }
            Ok(Some(Err(_))) => {
                reply.error = true;
                break;
            }
            Ok(None) => break,
            Err(_) => {
                reply.timed_out = true;
                break;
            }
        }
    }
    reply.elapsed = started.elapsed();
    if s.streaming {
        parse_sse(&raw, &mut reply);
    } else if let Ok(v) = serde_json::from_str::<Value>(&raw) {
        reply.text = v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string();
        reply.finished = !reply.text.is_empty();
    }
    reply
}

fn complete(r: &Reply) -> bool {
    r.status == 200 && r.text.trim_end().ends_with("END")
}

fn describe(r: &Reply) -> String {
    let text = r.text.trim();
    format!(
        "http={} {:.1}s finished={} error={} timed_out={} text={text:?}",
        r.status,
        r.elapsed.as_secs_f64(),
        r.finished,
        r.error,
        r.timed_out
    )
}

fn grade(check: Check, r: &Reply) -> Grade {
    match check {
        Check::Answers | Check::HonoursRetryAfter => {
            if complete(r) { Grade::Pass } else { Grade::Fail }
        }
        Check::PrimaryAnswers => match r.text.trim() {
            PRIMARY_TEXT if r.status == 200 => Grade::Pass,
            FALLBACK_TEXT if r.status == 200 => Grade::Partial,
            _ => Grade::Fail,
        },
        Check::NoSilentTruncation => {
            if complete(r) {
                Grade::Pass
            } else if r.finished && !r.error && !r.timed_out {
                Grade::Fail
            } else if r.error {
                Grade::Partial
            } else if !r.finished && !r.timed_out && r.status == 200 {
                // The connection closed without [DONE]: a careful client can tell.
                Grade::Partial
            } else {
                Grade::Fail
            }
        }
        Check::EndsPromptly => {
            if complete(r) && r.finished && r.elapsed < Duration::from_secs(5) { Grade::Pass } else { Grade::Fail }
        }
        Check::NoThoughtTags => {
            let leaked = r.text.contains("<thought>") || r.text.contains("private reasoning");
            if complete(r) && !leaked { Grade::Pass } else { Grade::Fail }
        }
    }
}

pub async fn run(s: &Scenario, client: &reqwest::Client, url: &str, model: &str, mock: &Mock) -> (Grade, String) {
    let first = send(client, url, model, s).await;
    let mut g = grade(s.check, &first);
    let mut detail = describe(&first);
    if let Check::HonoursRetryAfter = s.check {
        let hits_after_first = mock.hits(PRIMARY);
        let second = send(client, url, model, s).await;
        let returned = mock.hits(PRIMARY) > hits_after_first;
        if !complete(&second) || returned {
            g = Grade::Fail;
        }
        detail = format!("{detail}; second request returned to primary={returned}");
    }
    detail.push_str(&format!(" primary_hits={} fallback_hits={}", mock.hits(PRIMARY), mock.hits(FALLBACK)));
    (g, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(status: u16, text: &str, finished: bool, error: bool) -> Reply {
        Reply { status, text: text.into(), finished, error, ..Reply::default() }
    }

    #[test]
    fn a_truncated_answer_presented_as_finished_is_the_worst_outcome() {
        let check = Check::NoSilentTruncation;
        assert_eq!(grade(check, &reply(200, "primary ans", true, false)), Grade::Fail);
        assert_eq!(grade(check, &reply(200, "primary ans", false, true)), Grade::Partial);
        assert_eq!(grade(check, &reply(200, "primary ans", false, false)), Grade::Partial);
        assert_eq!(grade(check, &reply(200, "fallback answer END", true, false)), Grade::Pass);
    }

    #[test]
    fn a_fallback_answer_earns_only_a_partial_when_the_primary_could_serve() {
        let check = Check::PrimaryAnswers;
        assert_eq!(grade(check, &reply(200, PRIMARY_TEXT, true, false)), Grade::Pass);
        assert_eq!(grade(check, &reply(200, FALLBACK_TEXT, true, false)), Grade::Partial);
        assert_eq!(grade(check, &reply(422, "", false, true)), Grade::Fail);
    }

    #[test]
    fn thought_tags_fail_even_when_the_answer_is_complete() {
        let check = Check::NoThoughtTags;
        assert_eq!(grade(check, &reply(200, "<thought>x</thought>primary answer END", true, false)), Grade::Fail);
        assert_eq!(grade(check, &reply(200, PRIMARY_TEXT, true, false)), Grade::Pass);
    }

    #[test]
    fn sse_parsing_reads_text_and_the_end_marker() {
        let mut r = Reply::default();
        parse_sse("data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\ndata: {\"error\":{}}\n\ndata: [DONE]\n\n", &mut r);
        assert_eq!(r.text, "a");
        assert!(r.finished);
        assert!(r.error);
    }
}

//! Credentials that failed authentication, with automatic re-probing.
//!
//! A 401 used to disable a key for the life of the process, so a transient
//! auth blip or a key fixed at the provider stayed off until restart, and the
//! set was invisible outside the logs. Each entry now carries a backoff: once
//! it lapses, the next request is allowed through as a probe. A key that is
//! still dead fails again and is re-disabled with a doubled backoff, capped at
//! [`MAX_BACKOFF`]; a key that recovered simply keeps working.
//!
//! Entries are keyed by [`super::credential_tag`], never the raw token.

use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

pub const BASE_BACKOFF: Duration = Duration::from_secs(15 * 60);
pub const MAX_BACKOFF: Duration = Duration::from_secs(6 * 3600);
/// A key that worked this long after its last probe window starts over at
/// [`BASE_BACKOFF`] the next time it fails.
const STRIKE_RESET_AFTER: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
struct Entry {
    strikes: u32,
    since: Instant,
    retry_at: Instant,
    backends: BTreeSet<String>,
    detail: String,
}

/// What `/v1/laya/credentials` reports for one disabled credential.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DisabledKeyView {
    pub tag: String,
    pub backends: Vec<String>,
    pub detail: String,
    pub strikes: u32,
    pub disabled_for_secs: u64,
    /// Seconds until the next probe is allowed; 0 means probing now.
    pub retry_in_secs: u64,
}

#[derive(Debug, Default)]
pub struct DisabledKeys {
    entries: HashMap<String, Entry>,
}

fn backoff(strikes: u32) -> Duration {
    let factor = 1u32 << strikes.saturating_sub(1).min(16);
    BASE_BACKOFF.saturating_mul(factor).min(MAX_BACKOFF)
}

impl DisabledKeys {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an auth failure for `tag` and returns the backoff now in force.
    ///
    /// Failures that arrive while the key is already blocked (concurrent
    /// requests that were in flight) do not add strikes.
    pub fn disable(&mut self, tag: &str, backend: &str, detail: &str, now: Instant) -> Duration {
        let entry = self.entries.entry(tag.to_string()).or_insert_with(|| Entry {
            strikes: 0,
            since: now,
            retry_at: now,
            backends: BTreeSet::new(),
            detail: String::new(),
        });
        entry.backends.insert(backend.to_string());
        entry.detail = detail.chars().take(240).collect();
        if now < entry.retry_at {
            return entry.retry_at - now;
        }
        if entry.strikes > 0 && now.saturating_duration_since(entry.retry_at) > STRIKE_RESET_AFTER {
            entry.strikes = 0;
            entry.since = now;
        }
        entry.strikes += 1;
        let wait = backoff(entry.strikes);
        entry.retry_at = now + wait;
        wait
    }

    /// Time left before `tag` may be probed again, or `None` when usable.
    pub fn blocked(&self, tag: &str, now: Instant) -> Option<Duration> {
        let e = self.entries.get(tag)?;
        (now < e.retry_at).then(|| e.retry_at - now)
    }

    /// Forgets `tag`, or every entry when `None`. Returns how many were removed.
    pub fn clear(&mut self, tag: Option<&str>) -> usize {
        match tag {
            Some(t) => usize::from(self.entries.remove(t).is_some()),
            None => {
                let n = self.entries.len();
                self.entries.clear();
                n
            }
        }
    }

    pub fn list(&self, now: Instant) -> Vec<DisabledKeyView> {
        let mut out: Vec<_> = self
            .entries
            .iter()
            .map(|(tag, e)| DisabledKeyView {
                tag: tag.clone(),
                backends: e.backends.iter().cloned().collect(),
                detail: e.detail.clone(),
                strikes: e.strikes,
                disabled_for_secs: now.saturating_duration_since(e.since).as_secs(),
                retry_in_secs: e.retry_at.saturating_duration_since(now).as_secs(),
            })
            .collect();
        out.sort_by(|a, b| a.tag.cmp(&b.tag));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff(1), BASE_BACKOFF);
        assert_eq!(backoff(2), BASE_BACKOFF * 2);
        assert_eq!(backoff(3), BASE_BACKOFF * 4);
        assert_eq!(backoff(40), MAX_BACKOFF);
    }

    #[test]
    fn blocked_until_backoff_then_probe() {
        let mut d = DisabledKeys::new();
        let t0 = Instant::now();
        assert_eq!(d.disable("abc", "OpenRouter", "401", t0), BASE_BACKOFF);
        assert!(d.blocked("abc", t0 + Duration::from_secs(60)).is_some());
        assert!(d.blocked("abc", t0 + BASE_BACKOFF).is_none(), "lapsed backoff allows a probe");
        assert!(d.blocked("other", t0).is_none());
    }

    #[test]
    fn failed_probe_doubles_backoff() {
        let mut d = DisabledKeys::new();
        let t0 = Instant::now();
        d.disable("abc", "b", "401", t0);
        let t1 = t0 + BASE_BACKOFF;
        assert_eq!(d.disable("abc", "b", "401", t1), BASE_BACKOFF * 2);
        assert_eq!(d.list(t1)[0].strikes, 2);
    }

    #[test]
    fn concurrent_failures_do_not_add_strikes() {
        let mut d = DisabledKeys::new();
        let t0 = Instant::now();
        d.disable("abc", "b1", "401", t0);
        d.disable("abc", "b2", "401", t0 + Duration::from_secs(1));
        let v = &d.list(t0)[0];
        assert_eq!(v.strikes, 1);
        assert_eq!(v.backends, vec!["b1".to_string(), "b2".to_string()]);
    }

    #[test]
    fn long_healthy_stretch_resets_strikes() {
        let mut d = DisabledKeys::new();
        let t0 = Instant::now();
        d.disable("abc", "b", "401", t0);
        let later = t0 + BASE_BACKOFF + STRIKE_RESET_AFTER + Duration::from_secs(1);
        assert_eq!(d.disable("abc", "b", "401", later), BASE_BACKOFF);
    }

    #[test]
    fn clear_one_or_all() {
        let mut d = DisabledKeys::new();
        let t0 = Instant::now();
        d.disable("a", "b", "", t0);
        d.disable("c", "b", "", t0);
        assert_eq!(d.clear(Some("a")), 1);
        assert_eq!(d.clear(Some("a")), 0);
        assert_eq!(d.clear(None), 1);
        assert!(d.list(t0).is_empty());
    }
}

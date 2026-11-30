//! Time-of-use pricing applied to a failover chain.
//!
//! While a provider is in a peak window ([`crate::config::peak`]), each of its
//! backends with a configured substitute gets that substitute inserted just
//! ahead of it. The original stays in the chain as the fallback, so peak
//! pricing never makes a request fail; it only changes who is tried first.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::clock::UtcParts;
use crate::config::{load_provider_config, peak::PeakSchedule};
use crate::credentials::backend_cooldown_key;
use crate::providers::{resolve_explicit_model, section_for, BackendTarget};

/// Peak schedules by provider section, loaded once per process.
pub fn schedules() -> &'static HashMap<String, PeakSchedule> {
    static SCHEDULES: OnceLock<HashMap<String, PeakSchedule>> = OnceLock::new();
    SCHEDULES.get_or_init(|| {
        load_provider_config().0.into_iter().filter_map(|(name, section)| section.peak.map(|p| (name, p))).collect()
    })
}

/// `(section, minutes left)` when `b`'s provider is in a peak window at `t`.
pub fn peak_for(schedules: &HashMap<String, PeakSchedule>, b: &BackendTarget, t: &UtcParts) -> Option<(&'static str, u32)> {
    let section = section_for(b)?;
    schedules.get(section)?.minutes_left(t).map(|left| (section, left))
}

/// Inserts peak substitutes ahead of their originals; returns one note per change.
pub fn apply_with(
    schedules: &HashMap<String, PeakSchedule>,
    chain: &mut Vec<BackendTarget>,
    creds: &HashMap<String, String>,
    t: &UtcParts,
) -> Vec<String> {
    let mut notes = Vec::new();
    let mut i = 0;
    while i < chain.len() {
        let Some((section, left)) = peak_for(schedules, &chain[i], t) else {
            i += 1;
            continue;
        };
        let substitute = schedules[section].substitute.get(&chain[i].model).and_then(|id| resolve_explicit_model(id, creds));
        let model = chain[i].model.clone();
        match substitute {
            None => notes.push(format!("{model} at {section} peak ({left} min left), no substitute")),
            Some(sub) => match chain.iter().position(|b| backend_cooldown_key(b) == backend_cooldown_key(&sub)) {
                Some(at) if at < i => notes.push(format!("{model} at {section} peak: {} already tried earlier", sub.model)),
                Some(at) => {
                    notes.push(format!("{model} at {section} peak ({left} min left): trying {} first", sub.model));
                    let sub = chain.remove(at);
                    chain.insert(i, sub);
                    i += 1;
                }
                None => {
                    notes.push(format!("{model} at {section} peak ({left} min left): trying {} first", sub.model));
                    chain.insert(i, sub);
                    i += 1;
                }
            },
        }
        i += 1;
    }
    notes
}

/// [`apply_with`] using the configured [`schedules`] and the current time.
pub fn apply(chain: &mut Vec<BackendTarget>, creds: &HashMap<String, String>) -> Vec<String> {
    if schedules().is_empty() {
        return Vec::new();
    }
    apply_with(schedules(), chain, creds, &UtcParts::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::deepseek;

    fn creds() -> HashMap<String, String> {
        [("DEEPSEEK_API_KEY", "ds-test"), ("OPENROUTER_API_KEY", "sk-or-test"), ("GEMINI_API_KEY", "g")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn schedules() -> HashMap<String, PeakSchedule> {
        let toml = "[deepseek.peak]\nutc = [\"06:00-10:00\"]\ndays = [\"mon\",\"tue\",\"wed\",\"thu\",\"fri\"]\n\
                    [deepseek.peak.substitute]\ndeepseek-chat = \"deepseek/deepseek-v4.1-flash-1017\"\n";
        let cfg = crate::config::ProvidersConfig::parse(toml).unwrap();
        cfg.0.into_iter().filter_map(|(n, s)| s.peak.map(|p| (n, p))).collect()
    }

    const WED_0800: i64 = 1_793_145_600 + 8 * 3_600;
    const SAT_0800: i64 = WED_0800 + 3 * 86_400;

    fn chain() -> Vec<BackendTarget> {
        let c = creds();
        vec![deepseek::deepseek_v3(&c).unwrap(), crate::providers::gemini::gemini_flash_free(&c).unwrap()]
    }

    #[test]
    fn peak_puts_the_substitute_first_and_keeps_the_original() {
        let mut ch = chain();
        let notes = apply_with(&schedules(), &mut ch, &creds(), &UtcParts::from_unix(WED_0800));
        let models: Vec<&str> = ch.iter().map(|b| b.model.as_str()).collect();
        assert_eq!(models, ["deepseek/deepseek-v4.1-flash-1017", "deepseek-chat", "gemini-3.5-flash"]);
        assert!(ch[0].url.contains("openrouter.ai"));
        assert!(notes[0].contains("120 min left"), "{notes:?}");
    }

    #[test]
    fn off_peak_changes_nothing() {
        let mut ch = chain();
        assert!(apply_with(&schedules(), &mut ch, &creds(), &UtcParts::from_unix(SAT_0800)).is_empty());
        assert_eq!(ch.len(), 2);
    }

    #[test]
    fn substitute_already_in_chain_is_not_duplicated() {
        let c = creds();
        let sub = resolve_explicit_model("deepseek/deepseek-v4.1-flash-1017", &c).unwrap();
        // Earlier in the chain: left alone, noted.
        let mut ch = vec![sub.clone(), deepseek::deepseek_v3(&c).unwrap()];
        let notes = apply_with(&schedules(), &mut ch, &c, &UtcParts::from_unix(WED_0800));
        assert_eq!(ch.len(), 2);
        assert!(notes[0].contains("already tried earlier"), "{notes:?}");
        // Later in the chain: moved ahead of the peak backend, not copied.
        let mut ch = vec![deepseek::deepseek_v3(&c).unwrap(), sub];
        apply_with(&schedules(), &mut ch, &c, &UtcParts::from_unix(WED_0800));
        let models: Vec<&str> = ch.iter().map(|b| b.model.as_str()).collect();
        assert_eq!(models, ["deepseek/deepseek-v4.1-flash-1017", "deepseek-chat"]);
    }
}

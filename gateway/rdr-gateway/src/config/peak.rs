//! Time-of-use pricing windows, per provider, from `providers.toml`:
//!
//! ```toml
//! [deepseek.peak]
//! utc = ["01:00-04:00", "06:00-10:00"]   # half-open windows, UTC
//! days = ["mon", "tue", "wed", "thu", "fri"]
//! holidays = ["2027-01-01"]              # off-peak all day
//!
//! [deepseek.peak.substitute]             # flat-priced equivalent to try first
//! deepseek-chat = "deepseek/deepseek-v4.1-flash-1017"
//! ```
//!
//! Only the schedule lives here; [`crate::routing::peak`] applies it to a chain.

use serde::Deserialize;
use std::collections::HashMap;

use crate::clock::{UtcParts, WEEKDAYS};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PeakSchedule {
    pub utc: Vec<String>,
    pub days: Vec<String>,
    pub holidays: Vec<String>,
    /// Model the provider is called with → explicit model id to try first at peak.
    pub substitute: HashMap<String, String>,
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h <= 24 && m < 60 && h * 60 + m <= 1_440).then_some(h * 60 + m)
}

fn parse_window(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.split_once('-')?;
    let (a, b) = (parse_hhmm(a)?, parse_hhmm(b)?);
    (a < b).then_some((a, b))
}

fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10 && b[4] == b'-' && b[7] == b'-' && s.chars().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

impl PeakSchedule {
    pub fn validate(&self) -> Result<(), String> {
        if self.utc.is_empty() {
            return Err("peak: utc needs at least one window".into());
        }
        if let Some(w) = self.utc.iter().find(|w| parse_window(w).is_none()) {
            return Err(format!("peak: bad window {w:?} (want \"HH:MM-HH:MM\", start before end)"));
        }
        if let Some(d) = self.days.iter().find(|d| !WEEKDAYS.contains(&d.to_lowercase().as_str())) {
            return Err(format!("peak: unknown day {d:?} (want mon..sun)"));
        }
        if let Some(h) = self.holidays.iter().find(|h| !is_date(h)) {
            return Err(format!("peak: bad holiday {h:?} (want YYYY-MM-DD)"));
        }
        Ok(())
    }

    /// Whether `t` falls in a peak window. Empty `days` means every day.
    pub fn is_peak(&self, t: &UtcParts) -> bool {
        if self.holidays.iter().any(|h| *h == t.date()) {
            return false;
        }
        let today = WEEKDAYS[t.weekday as usize];
        if !self.days.is_empty() && !self.days.iter().any(|d| d.eq_ignore_ascii_case(today)) {
            return false;
        }
        self.utc.iter().filter_map(|w| parse_window(w)).any(|(a, b)| (a..b).contains(&t.minute_of_day))
    }

    /// Minutes until the current peak window closes, when inside one.
    pub fn minutes_left(&self, t: &UtcParts) -> Option<u32> {
        if !self.is_peak(t) {
            return None;
        }
        self.utc
            .iter()
            .filter_map(|w| parse_window(w))
            .find(|(a, b)| (*a..*b).contains(&t.minute_of_day))
            .map(|(_, b)| b - t.minute_of_day)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deepseek() -> PeakSchedule {
        PeakSchedule {
            utc: vec!["01:00-04:00".into(), "06:00-10:00".into()],
            days: ["mon", "tue", "wed", "thu", "fri"].map(String::from).to_vec(),
            holidays: vec!["2026-10-01".into()],
            substitute: HashMap::new(),
        }
    }

    fn at(date_secs: i64, hh: i64, mm: i64) -> UtcParts {
        UtcParts::from_unix(date_secs + hh * 3_600 + mm * 60)
    }

    // 2026-10-28 (Wed), 2026-10-31 (Sat), 2026-10-01 (Thu, holiday) at 00:00 UTC.
    const WED: i64 = 1_793_145_600;
    const SAT: i64 = WED + 3 * 86_400;
    const HOLIDAY: i64 = WED - 27 * 86_400;

    #[test]
    fn weekday_windows_are_half_open() {
        let s = deepseek();
        assert!(s.is_peak(&at(WED, 6, 0)));
        assert!(s.is_peak(&at(WED, 9, 59)));
        assert!(!s.is_peak(&at(WED, 10, 0)));
        assert!(!s.is_peak(&at(WED, 5, 0)));
        assert_eq!(s.minutes_left(&at(WED, 9, 15)), Some(45));
        assert_eq!(s.minutes_left(&at(WED, 12, 0)), None);
    }

    #[test]
    fn weekends_and_holidays_are_off_peak() {
        let s = deepseek();
        assert!(!s.is_peak(&at(SAT, 7, 0)));
        assert_eq!(at(HOLIDAY, 0, 0).date(), "2026-10-01");
        assert!(!s.is_peak(&at(HOLIDAY, 7, 0)));
    }

    #[test]
    fn validation_catches_typos() {
        assert!(deepseek().validate().is_ok());
        for bad in [
            PeakSchedule { utc: vec!["10:00-06:00".into()], ..deepseek() },
            PeakSchedule { utc: vec!["6-10".into()], ..deepseek() },
            PeakSchedule { days: vec!["monday".into()], ..deepseek() },
            PeakSchedule { holidays: vec!["1/10/2026".into()], ..deepseek() },
            PeakSchedule { utc: vec![], ..deepseek() },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }
}

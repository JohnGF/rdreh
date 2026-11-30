//! UTC calendar parts from Unix time, without a date crate.

use std::time::{SystemTime, UNIX_EPOCH};

/// A UTC instant broken into the parts schedules care about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtcParts {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    /// 0 = Monday … 6 = Sunday.
    pub weekday: u32,
    pub minute_of_day: u32,
}

impl UtcParts {
    pub fn from_unix(secs: i64) -> Self {
        let days = secs.div_euclid(86_400);
        let minute_of_day = (secs.rem_euclid(86_400) / 60) as u32;
        // 1970-01-01 was a Thursday (weekday 3 with Monday = 0).
        let weekday = (days + 3).rem_euclid(7) as u32;
        let (year, month, day) = civil_from_days(days);
        Self { year, month, day, weekday, minute_of_day }
    }

    pub fn now() -> Self {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        Self::from_unix(secs)
    }

    /// `YYYY-MM-DD`.
    pub fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    pub fn hour(&self) -> u32 {
        self.minute_of_day / 60
    }

    /// 0..168: Monday 00h is 0, Sunday 23h is 167.
    pub fn hour_of_week(&self) -> u16 {
        (self.weekday * 24 + self.hour()) as u16
    }
}

/// Days since 1970-01-01 to (year, month, day); Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

pub const WEEKDAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_instants() {
        let epoch = UtcParts::from_unix(0);
        assert_eq!((epoch.date().as_str(), epoch.weekday, epoch.minute_of_day), ("1970-01-01", 3, 0));
        // 2026-10-28 10:27:31 UTC, a Wednesday.
        let t = UtcParts::from_unix(1_793_183_251);
        assert_eq!(t.date(), "2026-10-28");
        assert_eq!(WEEKDAYS[t.weekday as usize], "wed");
        assert_eq!(t.hour(), 10);
        assert_eq!(t.hour_of_week(), 2 * 24 + 10);
        // Leap day.
        assert_eq!(UtcParts::from_unix(1_709_164_800).date(), "2024-02-29");
    }
}

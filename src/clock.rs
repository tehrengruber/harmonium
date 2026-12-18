//! Epoch seconds read on the machine's own clock.
//!
//! Harmonium stamped UTC everywhere, on the grounds that local time needs a
//! timezone database and no extra dependency was worth it for a timestamp.
//! But the system already has that database, and `libc` is already a
//! dependency: asking it gives the time the user's own clock shows, which is
//! what a human reading a stamp expects. The C call is made fresh per stamp,
//! so changing the system timezone takes effect without a restart.
//!
//! Where the conversion cannot answer — a value past the range of the C
//! `time_t`, which only a corrupt or absurd timestamp reaches — the stamp
//! falls back to the UTC arithmetic that used to be the whole of it: same
//! shape, wrong clock.

use std::time::{SystemTime, UNIX_EPOCH};

/// A date and the time within it. `month` is 1..=12.
#[derive(Debug, PartialEq, Eq)]
pub struct Civil {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

/// The instant right now, as seconds since the epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// `secs` as the C library reads them: the local zone, DST included.
fn local(secs: u64) -> Option<Civil> {
    let time = libc::time_t::try_from(secs).ok();
    let mut broken = unsafe { std::mem::zeroed::<libc::tm>() };
    let ok = match time {
        // localtime_r and localtime_s are the thread-safe entry points; the
        // Windows one takes its arguments the other way round and returns an
        // error code instead of a null pointer.
        #[cfg(not(windows))]
        Some(time) => !(unsafe { libc::localtime_r(&time, &mut broken) }).is_null(),
        #[cfg(windows)]
        Some(time) => (unsafe { libc::localtime_s(&mut broken, &time) }) == 0,
        None => false,
    };
    if !ok {
        return None;
    }
    // The tm fields are ints with their own conventions: years since 1900,
    // months from 0. A field outside its range means the C library handed
    // back something we do not understand, and the UTC arithmetic takes over.
    let field =
        |v: libc::c_int, lo: libc::c_int, hi: libc::c_int, add: libc::c_int| -> Option<u32> {
            u32::try_from((lo..=hi).contains(&v).then_some(v + add)?).ok()
        };
    Some(Civil {
        year: i64::from(broken.tm_year) + 1900,
        month: field(broken.tm_mon, 0, 11, 1)?,
        day: field(broken.tm_mday, 1, 31, 0)?,
        hour: field(broken.tm_hour, 0, 23, 0)?,
        minute: field(broken.tm_min, 0, 59, 0)?,
        second: field(broken.tm_sec, 0, 60, 0)?,
    })
}

/// `secs` as UTC, by Howard Hinnant's days-to-civil: no timezone database,
/// which is exactly why the stamps used to be UTC. Kept as the fallback.
fn utc(secs: u64) -> Civil {
    let days = (secs / 86_400) as i64;
    let day = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    Civil {
        year: yoe + era * 400 + i64::from(m <= 2),
        month: m as u32,
        day: d as u32,
        hour: (day / 3600) as u32,
        minute: ((day % 3600) / 60) as u32,
        second: (day % 60) as u32,
    }
}

fn civil(secs: u64) -> Civil {
    local(secs).unwrap_or_else(|| utc(secs))
}

/// `HH:MM:SS`, for the log panel and the restart rule.
pub fn hhmmss(secs: u64) -> String {
    let t = civil(secs);
    format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second)
}

/// `HH:MM`, for the message stamps.
pub fn hhmm(secs: u64) -> String {
    let t = civil(secs);
    format!("{:02}:{:02}", t.hour, t.minute)
}

/// `YYYY-MM-DD HH:MM`, for the review and state stamps.
pub fn datetime(secs: u64) -> String {
    let t = civil(secs);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        t.year, t.month, t.day, t.hour, t.minute
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_utc_fallback_is_right() {
        let t = utc(1_764_943_320);
        assert_eq!(
            (t.year, t.month, t.day, t.hour, t.minute),
            (2025, 12, 5, 14, 2)
        );
        let epoch = utc(0);
        assert_eq!(
            (epoch.year, epoch.month, epoch.day, epoch.hour, epoch.minute),
            (1970, 1, 1, 0, 0)
        );
        // A leap day, which the arithmetic has to get right on its own.
        let leap = utc(951_782_400);
        assert_eq!(
            (leap.year, leap.month, leap.day, leap.hour, leap.second),
            (2000, 2, 29, 0, 0)
        );
    }

    #[test]
    fn a_time_the_c_cannot_take_falls_back_to_utc() {
        // Not a time_t on any platform: the stamps keep their shape and show
        // UTC rather than panicking or going blank.
        assert!(local(u64::MAX).is_none());
        assert_eq!(civil(u64::MAX), utc(u64::MAX));
    }

    #[test]
    fn the_system_conversion_answers_for_normal_instants() {
        // Whatever zone the machine is on, every day of a year's worth of
        // instants must survive local()'s field checks. December is the
        // interesting month: tm_mon is 0-based, so a check in the wrong
        // place rejects it.
        let first_noon = 1_735_726_800; // 2025-01-01 11:00 UTC
        for day in 0..400 {
            let secs = first_noon + day * 86_400;
            assert!(local(secs).is_some(), "day {day}: local({secs}) was None");
        }
    }

    #[test]
    fn the_stamps_have_a_fixed_shape() {
        for secs in [0, 951_782_400, 1_764_943_320] {
            assert_eq!(hhmm(secs).len(), 5, "{secs}");
            assert_eq!(hhmmss(secs).len(), 8, "{secs}");
            assert_eq!(datetime(secs).len(), 16, "{secs}");
        }
    }
}

//! Timestamps: RFC 3339, UTC.

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Now, to the millisecond, for entries.
pub fn now_ms() -> String {
    at_ms(OffsetDateTime::now_utc())
}

/// Now, as Unix time in milliseconds.
pub fn unix_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

/// `secs` seconds ago, as `now_ms` writes it (so they compare as text).
pub fn ms_ago(secs: i64) -> String {
    at_ms(OffsetDateTime::now_utc() - time::Duration::seconds(secs))
}

/// A Unix time in milliseconds, as `now_ms` writes one; `None` for a time
/// RFC 3339 can't write (a year before 0 or after 9999), which only untrusted
/// input asks for.
pub fn from_unix_ms(ms: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000).ok().filter(|t| (0..=9999).contains(&t.year())).map(at_ms)
}

fn at_ms(t: OffsetDateTime) -> String {
    let ms = t.millisecond();
    let t = t.replace_nanosecond(0).expect("zero is valid");
    let s = t.format(&Rfc3339).expect("format time");
    // 2026-11-17T10:00:00Z → 2026-11-17T10:00:00.123Z
    format!("{}.{ms:03}Z", s.trim_end_matches('Z'))
}

/// Now, to the second, for logs.
pub fn now() -> String {
    OffsetDateTime::now_utc().replace_nanosecond(0).expect("zero is valid").format(&Rfc3339).expect("format time")
}

pub fn parse(s: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).ok()
}

/// Seconds from `since` to now.
#[allow(dead_code)]
pub fn secs_since(since: &str) -> Option<i64> {
    Some((OffsetDateTime::now_utc() - parse(since)?).whole_seconds())
}

/// How long the Build and Review loops rest between steps: 5 seconds, or
/// `WH_LOOP_STEP_MS` (50 ms to 5 s), which the end-to-end suites set so they
/// don't spend most of their time waiting out steps. Read once.
pub fn loop_step() -> std::time::Duration {
    static STEP: std::sync::OnceLock<std::time::Duration> = std::sync::OnceLock::new();
    *STEP.get_or_init(|| step_from(std::env::var("WH_LOOP_STEP_MS").ok().as_deref()))
}

fn step_from(v: Option<&str>) -> std::time::Duration {
    v.and_then(|s| s.trim().parse::<u64>().ok()).map_or(std::time::Duration::from_secs(5), |ms| std::time::Duration::from_millis(ms.clamp(50, 5000)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn loop_step_is_5s_unless_asked_and_kept_in_bounds() {
        assert_eq!(super::step_from(None), Duration::from_secs(5));
        assert_eq!(super::step_from(Some("250")), Duration::from_millis(250));
        assert_eq!(super::step_from(Some(" 400 ")), Duration::from_millis(400));
        // Too small would spin; too big would stall a hub that set it by mistake.
        assert_eq!(super::step_from(Some("0")), Duration::from_millis(50));
        assert_eq!(super::step_from(Some("600000")), Duration::from_secs(5));
        // Not a number: the default, never a panic.
        for bad in ["", "fast", "-1", "1.5", "99999999999999999999999"] {
            assert_eq!(super::step_from(Some(bad)), Duration::from_secs(5), "{bad:?}");
        }
    }

    #[test]
    fn ms_times_parse() {
        let t = super::now_ms();
        assert!(t.ends_with('Z') && t.contains('.'), "{t}");
        assert!(super::parse(&t).is_some(), "{t}");
    }
}

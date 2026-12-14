//! The one clock everything that measures time reads (docs/fleet-v2.md
//! §18.14, M3r1-S17): the dispatcher's facts and withdrawals, the links'
//! last exchanges, the demand's waits and the liveness sweep. A test or the
//! simulator gives a [`FakeClock`] and moves it by hand, so A3w's 150 s, row
//! 0's 10 min and T22's 40-minute aging bound run in CI with no waiting.
//!
//! Crate-level, with no I/O beyond the system clock.

/// Two clocks: a monotonic one for durations, and the wall clock for what's
/// written down.
pub trait Clock: Send + Sync {
    /// Milliseconds on a monotonic clock from an arbitrary origin, this process only.
    fn mono_ms(&self) -> u64;
    /// The wall clock, RFC 3339 UTC to the millisecond (`crate::time::now_ms`'s format).
    fn wall(&self) -> String;
}

/// `std::time::Instant` and `time::OffsetDateTime`: what `wh serve` runs on.
pub struct SystemClock;

impl Clock for SystemClock {
    fn mono_ms(&self) -> u64 {
        // One origin per process, so every reading compares with every other.
        static ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        ORIGIN.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
    }

    fn wall(&self) -> String {
        crate::time::now_ms()
    }
}

/// Both clocks moved by [`FakeClock::advance`] only: a test's or the
/// simulator's (§29.3).
#[cfg(any(test, feature = "faults"))]
pub struct FakeClock {
    /// Milliseconds since the clock was made.
    elapsed: std::sync::atomic::AtomicU64,
    /// The wall clock when it was made, in Unix milliseconds.
    wall_start_ms: i64,
}

#[cfg(any(test, feature = "faults"))]
impl FakeClock {
    /// A clock whose wall reads `wall_start` (RFC 3339) and whose monotonic
    /// clock reads 0, until it's advanced.
    pub fn at(wall_start: &str) -> Self {
        let t = crate::time::parse(wall_start).unwrap_or_else(|| panic!("{wall_start:?} isn't RFC 3339"));
        FakeClock { elapsed: Default::default(), wall_start_ms: (t.unix_timestamp_nanos() / 1_000_000) as i64 }
    }

    /// Moves both clocks on by `ms`.
    pub fn advance(&self, ms: u64) {
        self.elapsed.fetch_add(ms, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(any(test, feature = "faults"))]
impl Clock for FakeClock {
    fn mono_ms(&self) -> u64 {
        self.elapsed.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn wall(&self) -> String {
        crate::time::from_unix_ms(self.wall_start_ms + self.mono_ms() as i64).expect("a wall time RFC 3339 writes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_clock_never_goes_back() {
        let c = SystemClock;
        let (a, b) = (c.mono_ms(), c.mono_ms());
        assert!(b >= a);
        assert!(crate::time::parse(&c.wall()).is_some());
        assert_eq!(c.wall().len(), "2026-12-13T10:00:00.000Z".len());
    }

    #[test]
    fn a_fake_clock_moves_only_when_advanced() {
        let c = FakeClock::at("2026-12-13T10:00:00.000Z");
        assert_eq!((c.mono_ms(), c.wall().as_str()), (0, "2026-12-13T10:00:00.000Z"));
        c.advance(150_000);
        assert_eq!((c.mono_ms(), c.wall().as_str()), (150_000, "2026-12-13T10:02:30.000Z"));
        // Shared as the hub shares it.
        let shared: std::sync::Arc<dyn Clock> = std::sync::Arc::new(c);
        assert_eq!(shared.mono_ms(), 150_000);
    }
}

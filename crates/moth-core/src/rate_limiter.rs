//! Byte-rate limiting.
//!
//! A naive token bucket lets a paused-then-resumed download fire a multi-megabyte
//! burst that saturates the link and stalls every other connection. Moth instead
//! uses GCRA (a leaky bucket / virtual-scheduling rate limiter):
//!
//! Each caller asks for `n` bytes. The limiter keeps a "theoretical arrival
//! time" (TAT) - the instant at which the bucket would be full again. A request
//! is admissible if `TAT - burst_time <= now`, and it *reserves* its slot by
//! advancing the TAT, so concurrent connections are paced fairly and in FIFO
//! order rather than each independently bursting.
//!
//! The long-run rate is exactly the configured limit, with no bursts, and it
//! reacts to [`RateLimiter::set_rate`] immediately (no draining of a stale
//! bucket).
//!
//! This crate performs no I/O: [`RateLimiter::try_acquire`] and
//! [`CompositeRateLimiter::reserve`] return how long the caller must wait, and
//! the caller (in `moth-engine`, where tokio lives) does the sleeping with its
//! own cancellation token.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Upper bound on the instantaneous burst, in bytes.
const MAX_BURST_BYTES: f64 = 64.0 * 1024.0;

/// Wall-clock time in milliseconds. Injected so tests can drive a fake clock.
pub fn system_now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Snapshot of one limiter's state, for the stats panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimiterStats {
    /// Configured rate in bytes per second (`0`/non-finite means unlimited).
    pub rate: f64,
    /// Burst allowance in bytes.
    pub burst: f64,
    /// Milliseconds of reserved-but-untransferred capacity.
    pub debt_ms: f64,
    /// Bytes admitted so far by this limiter.
    pub granted: u64,
}

/// GCRA rate limiter for one byte stream.
#[derive(Clone)]
pub struct RateLimiter {
    rate: f64,
    burst: f64,
    now: fn() -> f64,
    /// Theoretical arrival time of the bucket, in ms on the injected clock.
    tat: f64,
    initialised: bool,
    total_granted: u64,
}

impl RateLimiter {
    /// A limiter using the system clock and the default burst.
    pub fn new(bytes_per_second: f64) -> Self {
        Self::with_clock(bytes_per_second, None, system_now_ms)
    }

    /// A limiter with an explicit burst and clock (the clock is for tests).
    ///
    /// The default burst is ~100 ms of traffic: enough to absorb a normal
    /// socket read without jitter, small enough that the limit still feels
    /// smooth. It is capped at 64 KiB so a fast link cannot accumulate a huge
    /// one-shot allowance, and floored at 1 byte so a very slow limit stays
    /// enforceable.
    pub fn with_clock(bytes_per_second: f64, burst_bytes: Option<f64>, now: fn() -> f64) -> Self {
        let rate = normalize_rate(bytes_per_second);
        let requested = burst_bytes.unwrap_or_else(|| (rate / 10.0).floor().max(1.0));
        let burst = requested.min(MAX_BURST_BYTES).max(1.0);
        Self {
            rate,
            burst,
            now,
            tat: 0.0,
            initialised: false,
            total_granted: 0,
        }
    }

    /// The configured rate in bytes per second.
    pub fn bytes_per_second(&self) -> f64 {
        self.rate
    }

    /// Whether the limiter admits everything immediately.
    pub fn is_unlimited(&self) -> bool {
        !self.rate.is_finite() || self.rate <= 0.0
    }

    /// Changes the rate, keeping outstanding debt meaningful.
    ///
    /// Raising the rate scales the outstanding debt by the ratio of the rates,
    /// so the new limit takes effect immediately instead of after the old debt
    /// drains. Switching to unlimited drops the debt entirely.
    pub fn set_rate(&mut self, bytes_per_second: f64) {
        let next = normalize_rate(bytes_per_second);
        let previous = self.rate;
        if next == previous {
            return;
        }
        self.rate = next;

        let current = (self.now)();
        if !self.initialised {
            self.tat = current;
            self.initialised = true;
            return;
        }
        if self.tat < current {
            // No outstanding debt; re-anchor.
            self.tat = current;
            return;
        }
        if next <= 0.0 {
            // Became unlimited: debt is meaningless, drop it.
            self.tat = current;
            return;
        }
        if next > previous && previous > 0.0 {
            let debt = self.tat - current;
            self.tat = current + debt * (previous / next);
        }
    }

    /// Reserves `bytes` of capacity and returns how long the caller must wait
    /// before the bytes are considered transferred. [`Duration::ZERO`] means
    /// "go now".
    ///
    /// The slot is reserved even when the caller must wait, which is what keeps
    /// concurrent connections paced instead of stampeding.
    pub fn try_acquire(&mut self, bytes: u64) -> Duration {
        if self.is_unlimited() || bytes == 0 {
            self.total_granted = self.total_granted.saturating_add(bytes);
            return Duration::ZERO;
        }
        let now = (self.now)();
        if !self.initialised {
            self.tat = now;
            self.initialised = true;
        }
        // Charge the full request even when it exceeds the burst window.
        // Clamping the charge to the burst would let a single large read pass
        // for free and silently break the long-run rate.
        let tat_base = self.tat.max(now);
        let allow_at = tat_base - (self.burst / self.rate) * 1000.0;
        self.tat = tat_base + (bytes as f64 / self.rate) * 1000.0;
        self.total_granted = self.total_granted.saturating_add(bytes);
        if allow_at <= now {
            Duration::ZERO
        } else {
            duration_from_ms((allow_at - now).ceil())
        }
    }

    /// Diagnostics for the stats panel.
    pub fn stats(&self) -> RateLimiterStats {
        RateLimiterStats {
            rate: self.rate,
            burst: self.burst,
            debt_ms: (self.tat - (self.now)()).max(0.0),
            granted: self.total_granted,
        }
    }
}

/// A global limiter combined with per-download limits.
///
/// The global and per-download admissions are reserved together, so a caller
/// waits for whichever of the two is slower rather than for both in turn.
pub struct CompositeRateLimiter {
    global: RateLimiter,
    per_download: BTreeMap<String, RateLimiter>,
    now: fn() -> f64,
}

impl CompositeRateLimiter {
    /// A composite limiter using the system clock.
    pub fn new(global_bytes_per_second: f64) -> Self {
        Self::with_clock(global_bytes_per_second, system_now_ms)
    }

    /// A composite limiter with an explicit clock (for tests).
    ///
    /// Unlike the TypeScript original, the clock is propagated to the
    /// per-download limiters too, so all limits are measured on one timeline.
    pub fn with_clock(global_bytes_per_second: f64, now: fn() -> f64) -> Self {
        Self {
            global: RateLimiter::with_clock(global_bytes_per_second, None, now),
            per_download: BTreeMap::new(),
            now,
        }
    }

    /// Updates the global limit.
    pub fn set_global_rate(&mut self, bytes_per_second: f64) {
        self.global.set_rate(bytes_per_second);
    }

    /// Registers or updates the limit for one download. `None` or a value
    /// `<= 0` clears it.
    pub fn set_per_download(&mut self, id: &str, bytes_per_second: Option<f64>) {
        match bytes_per_second {
            // `!(value <= 0.0)` mirrors the TypeScript check exactly (NaN is
            // registered as an unlimited limiter, as it was there).
            Some(value) if !(value <= 0.0) => {
                if let Some(existing) = self.per_download.get_mut(id) {
                    existing.set_rate(value);
                } else {
                    self.per_download
                        .insert(id.to_string(), RateLimiter::with_clock(value, None, self.now));
                }
            }
            _ => {
                self.per_download.remove(id);
            }
        }
    }

    /// Removes a download's limiter.
    pub fn remove(&mut self, id: &str) {
        self.per_download.remove(id);
    }

    /// Forgets accumulated debt for a download, e.g. right after a resume.
    pub fn reset(&mut self, id: &str) {
        self.per_download.remove(id);
    }

    /// Reserves `bytes` under the global and per-download limits and returns
    /// the longer of the two waits.
    ///
    /// Both reservations are taken up front, so no capacity is held back
    /// waiting for the other. A caller that must wait should sleep for the
    /// returned duration (with its cancellation token) before transferring.
    pub fn reserve(&mut self, id: &str, bytes: u64) -> Duration {
        if bytes == 0 {
            return Duration::ZERO;
        }
        let global_wait = if self.global.is_unlimited() {
            Duration::ZERO
        } else {
            self.global.try_acquire(bytes)
        };
        let local_wait = match self.per_download.get_mut(id) {
            Some(local) if !local.is_unlimited() => local.try_acquire(bytes),
            _ => Duration::ZERO,
        };
        global_wait.max(local_wait)
    }

    /// Diagnostics for the stats panel. Per-download entries are ordered by id.
    pub fn stats(&self) -> CompositeStats {
        CompositeStats {
            global: self.global.stats(),
            per_download: self
                .per_download
                .iter()
                .map(|(id, limiter)| (id.clone(), limiter.stats()))
                .collect(),
        }
    }
}

/// Snapshot of the composite limiter, for the stats panel.
#[derive(Debug, Clone)]
pub struct CompositeStats {
    pub global: RateLimiterStats,
    /// `(download id, limiter)` ordered by id.
    pub per_download: Vec<(String, RateLimiterStats)>,
}

/// Mirrors `Math.max(0, value)` from the TypeScript original, including NaN.
fn normalize_rate(value: f64) -> f64 {
    if value.is_nan() {
        value
    } else {
        value.max(0.0)
    }
}

fn duration_from_ms(milliseconds: f64) -> Duration {
    if !milliseconds.is_finite() || milliseconds <= 0.0 {
        Duration::ZERO
    } else {
        Duration::from_millis(milliseconds.min(u64::MAX as f64) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// Fake clock, in milliseconds, private to each test thread.
        static NOW_MS: Cell<f64> = const { Cell::new(0.0) };
    }

    fn fake_now() -> f64 {
        NOW_MS.with(Cell::get)
    }

    fn set_now(ms: f64) {
        NOW_MS.with(|clock| clock.set(ms));
    }

    fn advance(ms: f64) {
        set_now(fake_now() + ms);
    }

    fn limiter(rate: f64) -> RateLimiter {
        set_now(0.0);
        RateLimiter::with_clock(rate, None, fake_now)
    }

    #[test]
    fn is_unlimited_when_the_rate_is_zero_or_infinite() {
        for rate in [0.0, f64::INFINITY] {
            let mut limiter = limiter(rate);
            assert!(limiter.is_unlimited());
            assert_eq!(limiter.try_acquire(1_000_000), Duration::ZERO);
        }
    }

    #[test]
    fn lets_the_first_burst_through_immediately() {
        // 1000 B/s, burst capped at 100 ms of traffic = 100 B.
        let mut limiter = limiter(1000.0);
        assert_eq!(limiter.try_acquire(1000), Duration::ZERO);
    }

    #[test]
    fn is_not_a_no_op_at_low_transfer_rates() {
        // Regression: a 64 KiB burst *floor* made the burst window wider than
        // all the debt a sub-512 kbps limit could accumulate, so every request
        // was admitted instantly and the setting did nothing.
        let mut limiter = limiter(1000.0);
        assert_eq!(limiter.try_acquire(1000), Duration::ZERO);
        assert!(limiter.try_acquire(100) > Duration::ZERO);
    }

    #[test]
    fn paces_a_sustained_stream_at_the_configured_rate() {
        let mut limiter = limiter(1000.0);

        // GCRA grants a one-off allowance (burst + first packet) before pacing
        // begins, so measure the steady state after discarding the first
        // packets.
        let packet = 100u64;
        let warmup = 10;
        let measured = 90;
        let mut elapsed_ms = 0.0;

        for i in 0..warmup + measured {
            let wait = limiter.try_acquire(packet);
            if i >= warmup {
                elapsed_ms += wait.as_secs_f64() * 1000.0;
            }
            advance(wait.as_secs_f64() * 1000.0);
        }

        // In steady state each 100 B packet at 1000 B/s must cost ~100 ms.
        let seconds = elapsed_ms / 1000.0;
        let actual_rate = (measured * packet) as f64 / seconds;
        assert!(seconds > 0.0);
        assert!((actual_rate - 1000.0).abs() / 1000.0 < 0.01);
    }

    #[test]
    fn paces_each_packet_at_approximately_packet_over_rate_once_warm() {
        let mut limiter = limiter(1000.0);
        let mut waits = Vec::new();
        for _ in 0..12 {
            let wait = limiter.try_acquire(100);
            waits.push(wait);
            advance(wait.as_secs_f64() * 1000.0);
        }
        // Every wait after warm-up is one packet's worth of time.
        for wait in &waits[4..] {
            assert!(*wait >= Duration::from_millis(95));
            assert!(*wait <= Duration::from_millis(115));
        }
    }

    #[test]
    fn averages_the_configured_rate_over_a_long_run() {
        let rate = 10_000.0;
        let mut limiter = limiter(rate);

        let packet = 500u64;
        let mut elapsed_ms = 0.0;
        let iterations = 2000u64;
        for _ in 0..iterations {
            let wait = limiter.try_acquire(packet);
            elapsed_ms += wait.as_secs_f64() * 1000.0;
            advance(wait.as_secs_f64() * 1000.0);
        }
        let transferred = (packet * iterations) as f64;
        let seconds = elapsed_ms / 1000.0;
        assert!(seconds > 0.0);
        let actual = transferred / seconds;
        // Tolerance is the one-time burst (capped at 64 KiB) over the run total.
        let burst = rate.min(64.0 * 1024.0);
        let tolerance = (2.0 * burst) / transferred + 0.005;
        assert!((actual - rate).abs() / rate < tolerance);
    }

    #[test]
    fn paces_concurrent_callers_fairly_rather_than_letting_them_all_burst() {
        set_now(0.0);
        // A 250 B burst against four simultaneous 250 B requests: only two fit
        // inside the window, so the later callers must be delayed.
        let mut limiter = RateLimiter::with_clock(1000.0, Some(250.0), fake_now);
        let waits = [
            limiter.try_acquire(250),
            limiter.try_acquire(250),
            limiter.try_acquire(250),
            limiter.try_acquire(250),
        ];

        assert_eq!(waits[0], Duration::ZERO);
        assert_eq!(waits[1], Duration::ZERO); // still inside the burst window
        assert!(waits[2] > Duration::ZERO);
        assert!(waits[3] >= waits[2]);
        // After four 250 B reservations the bucket's theoretical arrival time
        // is 1000 ms (all 1000 B committed). The third caller was admitted at
        // `tat_before - burst` = 500 - 250 = 250 ms, the fourth at
        // 750 - 250 = 500 ms.
        assert_eq!(waits[2], Duration::from_millis(250));
        assert_eq!(waits[3], Duration::from_millis(500));
    }

    #[test]
    fn applies_a_raised_limit_immediately_instead_of_draining_old_debt() {
        let mut limiter = limiter(1000.0);

        // Build up a large debt at the slow rate.
        for _ in 0..20 {
            let wait = limiter.try_acquire(1000);
            advance(wait.as_secs_f64() * 1000.0);
        }
        assert!(limiter.stats().debt_ms > 0.0);

        // Raise the limit 10x; the next request must not be blocked by old debt.
        limiter.set_rate(10_000.0);
        let wait = limiter.try_acquire(1000);
        assert!(wait < Duration::from_millis(1000));
    }

    #[test]
    fn clears_debt_when_switched_to_unlimited() {
        let mut limiter = limiter(1000.0);
        for _ in 0..20 {
            let wait = limiter.try_acquire(1000);
            advance(wait.as_secs_f64() * 1000.0);
        }
        assert!(limiter.stats().debt_ms > 0.0);

        limiter.set_rate(0.0);
        assert!(limiter.is_unlimited());
        assert_eq!(limiter.try_acquire(1_000_000), Duration::ZERO);
    }

    #[test]
    fn treats_zero_byte_requests_as_free() {
        let mut limiter = limiter(1000.0);
        assert_eq!(limiter.try_acquire(0), Duration::ZERO);
        // Nothing was charged: a full burst is still available.
        assert_eq!(limiter.try_acquire(100), Duration::ZERO);
    }

    #[test]
    fn keeps_a_one_byte_floor_on_the_burst_for_slow_rates() {
        let mut limiter = limiter(0.5);
        // At 0.5 B/s the default burst is max(1, floor(0.05)) = 1 byte.
        assert!(limiter.stats().burst >= 1.0);
        // One byte of burst is admitted ahead of the clock, then pacing starts.
        assert_eq!(limiter.try_acquire(1), Duration::ZERO);
        assert_eq!(limiter.try_acquire(1), Duration::ZERO);
        assert!(limiter.try_acquire(1) > Duration::ZERO);
    }

    #[test]
    fn caps_the_burst_at_64_kib() {
        let limiter = limiter(1_000_000_000.0);
        assert_eq!(limiter.stats().burst, 64.0 * 1024.0);
    }

    fn composite(rate: f64) -> CompositeRateLimiter {
        set_now(0.0);
        CompositeRateLimiter::with_clock(rate, fake_now)
    }

    #[test]
    fn exposes_the_rate_and_updates_the_global_rate() {
        let mut limiter = limiter(1000.0);
        assert_eq!(limiter.bytes_per_second(), 1000.0);
        limiter.set_rate(2000.0);
        assert_eq!(limiter.bytes_per_second(), 2000.0);

        let mut composite = composite(1000.0);
        composite.set_global_rate(2000.0);
        assert_eq!(composite.stats().global.rate, 2000.0);
    }

    #[test]
    fn composite_lets_everything_through_when_no_limits_are_set() {
        let mut composite = composite(0.0);
        assert_eq!(composite.reserve("a", 1_000_000), Duration::ZERO);
        assert_eq!(composite.reserve("a", 0), Duration::ZERO);
    }

    #[test]
    fn composite_applies_the_global_limit() {
        let composite = composite(1000.0);
        assert_eq!(composite.stats().global.rate, 1000.0);
    }

    #[test]
    fn composite_registers_and_clears_per_download_limiters() {
        let mut composite = composite(0.0);
        composite.set_per_download("a", Some(500.0));
        assert_eq!(
            composite
                .stats()
                .per_download
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["a"]
        );

        composite.set_per_download("a", Some(800.0));
        assert_eq!(composite.stats().per_download[0].1.rate, 800.0);

        // None and 0 both mean "no per-download limit".
        composite.set_per_download("a", None);
        assert!(composite.stats().per_download.is_empty());
        composite.set_per_download("a", Some(500.0));
        composite.set_per_download("a", Some(0.0));
        assert!(composite.stats().per_download.is_empty());

        composite.set_per_download("b", Some(100.0));
        composite.remove("b");
        assert!(composite.stats().per_download.is_empty());
    }

    #[test]
    fn composite_honours_the_tighter_per_download_limit() {
        // Global is effectively unlimited; the per-download limit must still bite.
        let mut composite = composite(0.0);
        composite.set_per_download("slow", Some(1000.0));

        // The first reservation is granted immediately (burst + one packet).
        assert_eq!(composite.reserve("slow", 1000), Duration::ZERO);

        // The next 1000 B at 1000 B/s must wait for the 100 ms burst window to
        // catch up: 1000 ms of work minus 100 ms of burst.
        let wait = composite.reserve("slow", 1000);
        assert!(wait >= Duration::from_millis(899));
        assert!(wait <= Duration::from_millis(901));
    }

    #[test]
    fn composite_honours_the_tighter_global_limit() {
        let mut composite = composite(1000.0);
        assert_eq!(composite.reserve("a", 1000), Duration::ZERO);
        let wait = composite.reserve("a", 1000);
        assert!(wait >= Duration::from_millis(899));
        assert!(wait <= Duration::from_millis(901));
    }

    #[test]
    fn composite_reserves_both_limits_in_one_pass() {
        let mut composite = composite(1000.0);
        composite.set_per_download("a", Some(500.0));

        // The first 100 B fits both bursts.
        assert_eq!(composite.reserve("a", 100), Duration::ZERO);

        // The global limiter now has 100 B of debt at 1000 B/s and the local
        // one 100 B at 500 B/s, so the local limiter is the stricter one.
        let wait = composite.reserve("a", 100);
        assert!(wait >= Duration::from_millis(99));
        assert!(wait <= Duration::from_millis(101));

        // Both limiters advanced: neither reservation was deferred.
        let stats = composite.stats();
        assert!(stats.global.debt_ms > 0.0);
        assert!(stats.per_download[0].1.debt_ms > stats.global.debt_ms);
    }

    #[test]
    fn composite_reset_forgets_debt() {
        let mut composite = composite(1000.0);
        composite.set_per_download("a", Some(1000.0));
        composite.reserve("a", 1000);
        composite.reserve("a", 1000);
        assert!(composite.stats().per_download[0].1.debt_ms > 0.0);

        composite.reset("a");
        assert!(composite.stats().per_download.is_empty());
    }
}

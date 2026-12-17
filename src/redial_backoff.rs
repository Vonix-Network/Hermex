//! Relay redial backoff, ported from `gateway/relay/redial_backoff.py` (v1.0.5).
//!
//! The window doubles per failed attempt (capped at 30 doublings) and `next_delay` draws
//! uniformly from `[0, window]`. A connection that stays up for `stable_after_s` resets the
//! attempt counter; the `1013` (try again later) close code counts as an attempt failure.

use std::time::Instant;

/// WebSocket close code "try again later"; counts against the backoff even on a clean close.
pub const CLOSE_TRY_AGAIN_LATER: u16 = 1013;

const DEFAULT_FIRST_WINDOW_S: f64 = 5.0;
const DEFAULT_MAX_WINDOW_S: f64 = 60.0;
const DEFAULT_STABLE_AFTER_S: f64 = 60.0;

fn monotonic_now() -> f64 {
    use std::sync::LazyLock;
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}

/// Jittered exponential backoff for reconnecting a relay channel.
pub struct RedialBackoff {
    first_window_s: f64,
    max_window_s: f64,
    stable_after_s: f64,
    rng: Box<dyn FnMut() -> f64 + Send>,
    clock: Box<dyn Fn() -> f64 + Send>,
    /// Number of failures since the last stable connection.
    pub attempt: u32,
    /// `(connection_id, up_since_seconds)` of the current open connection.
    up: Option<(Option<u64>, f64)>,
}

impl Default for RedialBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl RedialBackoff {
    /// Default windows (`5s` first, `60s` cap, `60s` stable threshold).
    #[must_use]
    pub fn new() -> Self {
        Self::with_settings(
            DEFAULT_FIRST_WINDOW_S,
            DEFAULT_MAX_WINDOW_S,
            DEFAULT_STABLE_AFTER_S,
            || rand::random::<f64>(),
            monotonic_now,
        )
    }

    /// Custom windows with the production RNG and monotonic clock.
    #[must_use]
    pub fn with_windows(first_window_s: f64, max_window_s: f64, stable_after_s: f64) -> Self {
        Self::with_settings(
            first_window_s,
            max_window_s,
            stable_after_s,
            || rand::random::<f64>(),
            monotonic_now,
        )
    }

    /// Fully injectable constructor for deterministic tests: `rng` returns a value in `[0, 1)`.
    #[must_use]
    pub fn with_settings<R, C>(
        first_window_s: f64,
        max_window_s: f64,
        stable_after_s: f64,
        rng: R,
        clock: C,
    ) -> Self
    where
        R: FnMut() -> f64 + Send + 'static,
        C: Fn() -> f64 + Send + 'static,
    {
        Self {
            first_window_s,
            max_window_s,
            stable_after_s,
            rng: Box::new(rng),
            clock: Box::new(clock),
            attempt: 0,
            up: None,
        }
    }

    /// Current maximum delay, `min(max_window_s, first_window_s * 2**attempt)`.
    #[must_use]
    pub fn window(&self) -> f64 {
        let factor = 2f64.powi(self.attempt.min(30) as i32);
        self.max_window_s.min(self.first_window_s * factor)
    }

    /// Draw a jittered delay from the current window, then account for one more failed attempt.
    pub fn next_delay(&mut self) -> f64 {
        let fraction = (self.rng)();
        let delay = fraction * self.window();
        self.attempt = self.attempt.saturating_add(1);
        delay
    }

    /// Record that `connection` came up. Re-reporting the same still-open connection keeps the
    /// original up-since timestamp.
    pub fn connection_up(&mut self, connection: Option<u64>) {
        let already = self
            .up
            .as_ref()
            .is_some_and(|(current, _)| *current == connection);
        if !already {
            self.up = Some((connection, (self.clock)()));
        }
    }

    /// Record that `connection` went down. A late down event for an older connection is ignored.
    /// A connection that stayed up long enough resets the attempt counter; a `1013` close still
    /// counts as a failed attempt.
    pub fn connection_down(&mut self, connection: Option<u64>, close_code: Option<u16>) {
        if let Some((current, up_since)) = self.up.take() {
            if current != connection {
                self.up = Some((current, up_since));
                return;
            }
            if (self.clock)() - up_since >= self.stable_after_s {
                self.attempt = 0;
            }
        }
        if close_code == Some(CLOSE_TRY_AGAIN_LATER) {
            self.attempt = self.attempt.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn deterministic(now: &Arc<Mutex<f64>>) -> RedialBackoff {
        let clock_now = Arc::clone(now);
        RedialBackoff::with_settings(
            5.0,
            60.0,
            60.0,
            || 0.5,
            move || *clock_now.lock().unwrap(),
        )
    }

    fn set_now(now: &Arc<Mutex<f64>>, value: f64) {
        *now.lock().unwrap() = value;
    }

    #[test]
    fn window_doubles_and_caps() {
        let now = Arc::new(Mutex::new(0.0));
        let mut backoff = deterministic(&now);
        assert_eq!(backoff.window(), 5.0);
        assert_eq!(backoff.next_delay(), 2.5);
        assert_eq!(backoff.attempt, 1);
        assert_eq!(backoff.window(), 10.0);
        backoff.attempt = 30;
        assert_eq!(backoff.window(), 60.0);
    }

    #[test]
    fn stable_connection_resets_attempts_but_1013_counts() {
        let now = Arc::new(Mutex::new(0.0));
        let mut backoff = deterministic(&now);
        backoff.attempt = 4;
        backoff.connection_up(Some(1));
        set_now(&now, 61.0);
        backoff.connection_down(Some(1), None);
        assert_eq!(backoff.attempt, 0);

        backoff.connection_up(Some(2));
        set_now(&now, 121.0);
        backoff.connection_down(Some(2), Some(CLOSE_TRY_AGAIN_LATER));
        assert_eq!(backoff.attempt, 1);
    }

    #[test]
    fn stale_down_event_and_repeated_up_are_ignored() {
        let now = Arc::new(Mutex::new(0.0));
        let mut backoff = deterministic(&now);
        backoff.attempt = 3;
        backoff.connection_up(Some(1));
        set_now(&now, 30.0);
        backoff.connection_up(Some(1));
        set_now(&now, 61.0);
        backoff.connection_down(Some(2), None);
        assert_eq!(backoff.attempt, 3);
        backoff.connection_down(Some(1), None);
        assert_eq!(backoff.attempt, 0);
    }
}

//! Clock sync: estimating the server tick from `ServerTime` messages.
//!
//! Estimated server time at arrival = `tick * TICK_MS + rtt_ms / 2`. The
//! target offset is that minus the local monotonic time. The first sample
//! sets the offset directly; later samples slew it by at most 2 ms per
//! second of local time (never jump).

/// Server tick rate.
pub const TICK_HZ: u32 = 20;
/// Milliseconds per server tick.
pub const TICK_MS: f64 = 50.0;
/// Slew cap: milliseconds of offset moved per second of local time.
const SLEW_MS_PER_S: f64 = 2.0;

pub struct ClockSync {
    offset_ms: f64,
    initialised: bool,
    /// Local time of the last `on_server_time` call; the slew rule needs it.
    last_call_ms: Option<f64>,
}

impl ClockSync {
    pub fn new() -> Self {
        Self {
            offset_ms: 0.0,
            initialised: false,
            last_call_ms: None,
        }
    }

    /// A `ServerTime` arrived: the server's tick, its send time is unknown to
    /// us; `rtt_ms` is the transport's smoothed RTT; `local_ms` is our
    /// monotonic clock now.
    pub fn on_server_time(&mut self, tick: u32, rtt_ms: f64, local_ms: f64) {
        let estimated_server_ms = tick as f64 * TICK_MS + rtt_ms / 2.0;
        let target = estimated_server_ms - local_ms;
        if !self.initialised {
            self.offset_ms = target;
            self.initialised = true;
        } else if let Some(last) = self.last_call_ms {
            let elapsed_s = ((local_ms - last) / 1000.0).max(0.0);
            let max_move = SLEW_MS_PER_S * elapsed_s;
            let delta = (target - self.offset_ms).clamp(-max_move, max_move);
            self.offset_ms += delta;
        }
        self.last_call_ms = Some(local_ms);
    }

    /// The current offset (server time minus local time), ms (`MM_STATS`).
    pub fn offset_ms(&self) -> f64 {
        self.offset_ms
    }

    /// The server's tick now, as a fraction (e.g. 1234.6).
    pub fn server_tick_now(&self, local_ms: f64) -> f64 {
        (local_ms + self.offset_ms) / TICK_MS
    }
}

impl Default for ClockSync {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Reads the offset back through the public API.
    fn offset_of(c: &ClockSync, local_ms: f64) -> f64 {
        c.server_tick_now(local_ms) * TICK_MS - local_ms
    }

    #[test]
    fn first_sample_sets_offset() {
        let mut c = ClockSync::new();
        // tick 100 at rtt 40 ms, seen at local 1000: offset = 5000 + 20 - 1000.
        c.on_server_time(100, 40.0, 1000.0);
        assert!((offset_of(&c, 1000.0) - 4020.0).abs() < 1e-9);
        // The server was at tick 100.4 when local was 1000.
        assert!((c.server_tick_now(1000.0) - 100.4).abs() < 1e-9);
    }

    #[test]
    fn later_samples_slew_at_most_2ms_per_s() {
        let mut c = ClockSync::new();
        c.on_server_time(100, 0.0, 1000.0); // offset 4000
        // A target 200 ms further out, one second of local time later:
        // tick 124 seen at local 2000 -> target = 124 * 50 - 2000 = 4200.
        c.on_server_time(124, 0.0, 2000.0);
        let moved = offset_of(&c, 2000.0) - 4000.0;
        assert!(moved > 1.999 && moved <= 2.000_1, "moved {moved} in 1 s");
        // Same target, ten more seconds: at most 2 ms/s * 11 s = 22 ms more.
        // tick 324 seen at local 12000 -> 16200 - 12000 = 4200.
        c.on_server_time(324, 0.0, 12000.0);
        let moved = offset_of(&c, 12000.0) - 4000.0;
        assert!(moved > 21.999 && moved <= 22.000_1, "moved {moved} in 11 s");
    }

    #[test]
    fn server_tick_advances_20_per_second() {
        let mut c = ClockSync::new();
        c.on_server_time(100, 0.0, 1000.0);
        let t0 = c.server_tick_now(1000.0);
        let t1 = c.server_tick_now(2000.0);
        assert!((t1 - t0 - 20.0).abs() < 1e-9);
    }
}

//! Snapshot buffer and interpolation for remote players.
//!
//! Remote state is shown at `server_now − delay`. Between two snapshots the
//! position interpolates with cubic Hermite (tangents from the velocities),
//! the heading takes the shortest arc and the blend is linear. Past the newest
//! sample: extrapolate with the last velocity for at most 250 ms, then hold.
//! When samples resume after extrapolation or holding, blend from the last
//! shown position over 200 ms.

use std::collections::VecDeque;

const TWO_PI: f32 = std::f32::consts::TAU;
/// Extrapolation cap before holding, in milliseconds.
const HOLD_AFTER_MS: f64 = 250.0;
/// Blend-back duration when samples resume, in milliseconds.
const RESUME_BLEND_MS: f64 = 200.0;
/// Samples older than this are dropped.
const PRUNE_MS: f64 = 2000.0;
/// Delay bounds and shrink rate.
const DELAY_MIN_MS: f64 = 100.0;
const DELAY_MAX_MS: f64 = 250.0;
const SHRINK_MS_PER_S: f64 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// The sample's server time (`tick * 50`).
    pub t_ms: f64,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub blend: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shown {
    Interpolated(Sample),
    Extrapolated(Sample),
    Held(Sample),
    Empty,
}

pub struct RemoteTrack {
    samples: VecDeque<Sample>,
    delay_ms: f64,
    jitter_ms: f64,
    last_arrival_ms: Option<f64>,
    /// `t_ms` of the newest kept sample; the jitter rule needs it.
    last_t_ms: Option<f64>,
    /// The last shown sample, for the resume blend.
    last_shown: Option<Sample>,
    blend_from: Option<[f32; 3]>,
    blend_start_ms: Option<f64>,
    was_extrapolated: bool,
}

impl RemoteTrack {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::new(),
            delay_ms: DELAY_MIN_MS,
            jitter_ms: 0.0,
            last_arrival_ms: None,
            last_t_ms: None,
            last_shown: None,
            blend_from: None,
            blend_start_ms: None,
            was_extrapolated: false,
        }
    }

    /// Stores a sample. `t_ms`: the sample's server time (`tick * 50`);
    /// `arrival_ms`: the server time when it arrived.
    pub fn push(&mut self, s: Sample, arrival_ms: f64) {
        if let Some(newest) = self.samples.back() {
            if s.t_ms <= newest.t_ms {
                // Duplicate or late: ignore.
                return;
            }
            // Jitter: 0.9 * jitter + 0.1 * |arrival - expected_arrival|.
            let expected = self.last_arrival_ms.unwrap_or(arrival_ms)
                + (s.t_ms - self.last_t_ms.unwrap_or(s.t_ms));
            let dev = (arrival_ms - expected).abs();
            self.jitter_ms = 0.9 * self.jitter_ms + 0.1 * dev;
            // Delay rule.
            if s.t_ms < arrival_ms - self.delay_ms {
                // Arrived late: raise the buffer.
                self.delay_ms = self
                    .delay_ms
                    .max(2.0 * self.jitter_ms + 50.0)
                    .min(DELAY_MAX_MS);
            } else if let Some(last_arrival) = self.last_arrival_ms {
                // On time: shrink by 5 ms per second of server time.
                let elapsed_s = ((arrival_ms - last_arrival) / 1000.0).max(0.0);
                self.delay_ms = (self.delay_ms - SHRINK_MS_PER_S * elapsed_s).max(DELAY_MIN_MS);
            }
        }
        // Drop samples older than 2 s.
        while let Some(front) = self.samples.front() {
            if s.t_ms - front.t_ms > PRUNE_MS {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        self.samples.push_back(s);
        self.last_t_ms = Some(s.t_ms);
        self.last_arrival_ms = Some(arrival_ms);
    }

    /// What to show at server time `now_ms` (it shows `now_ms - delay`).
    pub fn sample_at(&mut self, now_ms: f64) -> Shown {
        if self.samples.is_empty() {
            return Shown::Empty;
        }
        let ts = now_ms - self.delay_ms;
        let mut shown = self.compute(ts);

        // Resume blend: first interpolated frame after extrapolation or hold.
        if matches!(shown, Shown::Interpolated(_))
            && self.was_extrapolated
            && let Some(from) = self.last_shown.map(|s| s.pos)
            && let Shown::Interpolated(s) = shown
        {
            self.blend_from = Some(from);
            self.blend_start_ms = Some(ts);
            shown = Shown::Interpolated(Sample { pos: from, ..s });
        }
        // Advance any running resume blend.
        if let (Some(from), Some(start)) = (self.blend_from, self.blend_start_ms)
            && let Shown::Interpolated(s) = shown
        {
            let u = ((ts - start) / RESUME_BLEND_MS).clamp(0.0, 1.0) as f32;
            if u >= 1.0 {
                self.blend_from = None;
                self.blend_start_ms = None;
            } else {
                shown = Shown::Interpolated(Sample {
                    pos: lerp3(from, s.pos, u),
                    ..s
                });
            }
        }
        // Bookkeeping for the next frame.
        if matches!(shown, Shown::Extrapolated(_) | Shown::Held(_)) {
            self.blend_from = None;
            self.blend_start_ms = None;
        }
        self.was_extrapolated = matches!(shown, Shown::Extrapolated(_) | Shown::Held(_));
        match shown {
            Shown::Interpolated(s) | Shown::Extrapolated(s) | Shown::Held(s) => {
                self.last_shown = Some(s);
            }
            Shown::Empty => {}
        }
        shown
    }

    /// The current buffer delay.
    pub fn delay_ms(&self) -> f64 {
        self.delay_ms
    }

    /// The smoothed arrival jitter (`MM_STATS`).
    pub fn jitter_ms(&self) -> f64 {
        self.jitter_ms
    }

    /// The sample shown last (`MM_STATS`); `None` before the first show.
    pub fn last_shown(&self) -> Option<Sample> {
        self.last_shown
    }

    /// The newest authoritative sample, if any (`MM_STATS`).
    pub fn newest(&self) -> Option<Sample> {
        self.samples.back().copied()
    }

    fn compute(&self, ts: f64) -> Shown {
        let Some(front) = self.samples.front().copied() else {
            return Shown::Empty;
        };
        let Some(newest) = self.samples.back().copied() else {
            return Shown::Empty;
        };
        if ts < front.t_ms {
            // Before the oldest sample: hold it.
            return Shown::Held(Sample { t_ms: ts, ..front });
        }
        // Find the bracketing pair.
        for i in 0..self.samples.len() - 1 {
            let a = self.samples[i];
            let b = self.samples[i + 1];
            if a.t_ms <= ts && ts <= b.t_ms {
                return Shown::Interpolated(interpolate(&a, &b, ts));
            }
        }
        // After the newest sample: extrapolate, then hold.
        if ts - newest.t_ms <= HOLD_AFTER_MS {
            Shown::Extrapolated(extrapolate(&newest, ts, ts))
        } else {
            Shown::Held(extrapolate(&newest, ts, newest.t_ms + HOLD_AFTER_MS))
        }
    }
}

impl Default for RemoteTrack {
    fn default() -> Self {
        Self::new()
    }
}

/// Shortest signed arc from a to b, in (-PI, PI].
pub fn wrap_angle(d: f32) -> f32 {
    let mut d = d.rem_euclid(TWO_PI);
    if d >= std::f32::consts::PI {
        d -= TWO_PI;
    }
    d
}

fn lerp3(a: [f32; 3], b: [f32; 3], u: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * u,
        a[1] + (b[1] - a[1]) * u,
        a[2] + (b[2] - a[2]) * u,
    ]
}

/// Cubic Hermite between two samples; tangents are `vel * dt`.
fn interpolate(a: &Sample, b: &Sample, ts: f64) -> Sample {
    let dt_ms = b.t_ms - a.t_ms;
    let u = (((ts - a.t_ms) / dt_ms) as f32).clamp(0.0, 1.0);
    let dt_s = (dt_ms / 1000.0) as f32;
    let m0 = [a.vel[0] * dt_s, a.vel[1] * dt_s, a.vel[2] * dt_s];
    let m1 = [b.vel[0] * dt_s, b.vel[1] * dt_s, b.vel[2] * dt_s];
    let u2 = u * u;
    let u3 = u2 * u;
    let h00 = 2.0 * u3 - 3.0 * u2 + 1.0;
    let h10 = u3 - 2.0 * u2 + u;
    let h01 = -2.0 * u3 + 3.0 * u2;
    let h11 = u3 - u2;
    let pos = [
        h00 * a.pos[0] + h10 * m0[0] + h01 * b.pos[0] + h11 * m1[0],
        h00 * a.pos[1] + h10 * m0[1] + h01 * b.pos[1] + h11 * m1[1],
        h00 * a.pos[2] + h10 * m0[2] + h01 * b.pos[2] + h11 * m1[2],
    ];
    let vel = lerp3(a.vel, b.vel, u);
    let heading = a.heading + wrap_angle(b.heading - a.heading) * u;
    let blend = a.blend + (b.blend - a.blend) * u;
    Sample {
        t_ms: ts,
        pos,
        vel,
        heading,
        blend,
    }
}

/// The newest sample extrapolated by `age_ms` milliseconds.
fn extrapolate(n: &Sample, ts: f64, age_ms: f64) -> Sample {
    let age_s = ((age_ms - n.t_ms).max(0.0) / 1000.0) as f32;
    Sample {
        t_ms: ts,
        pos: [
            n.pos[0] + n.vel[0] * age_s,
            n.pos[1] + n.vel[1] * age_s,
            n.pos[2] + n.vel[2] * age_s,
        ],
        vel: n.vel,
        heading: n.heading,
        blend: n.blend,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn sample(t_ms: f64, pos: [f32; 3], vel: [f32; 3], heading: f32) -> Sample {
        Sample {
            t_ms,
            pos,
            vel,
            heading,
            blend: 1.0,
        }
    }

    /// Extracts the shown position, panicking on `Empty`.
    fn pos_of(shown: Shown) -> [f32; 3] {
        match shown {
            Shown::Interpolated(s) | Shown::Extrapolated(s) | Shown::Held(s) => s.pos,
            Shown::Empty => panic!("empty"),
        }
    }

    #[test]
    fn interpolates_midpoint() {
        let mut t = RemoteTrack::new();
        assert_eq!(t.sample_at(0.0), Shown::Empty);
        let vel = [2.0, 0.0, 0.0];
        // Two samples 50 ms apart, constant velocity:
        // A at t=0 at the origin, B at t=50 at 0.1 m.
        t.push(sample(0.0, [0.0, 0.0, 0.0], vel, 0.0), 0.0);
        t.push(sample(50.0, [0.1, 0.0, 0.0], vel, 0.0), 50.0);
        // Delay is 100 ms: showing t=25 means now = 125.
        let shown = t.sample_at(125.0);
        let Shown::Interpolated(s) = shown else {
            panic!("expected interpolated, got {shown:?}");
        };
        assert!(
            (s.pos[0] - 0.05).abs() <= 0.001,
            "midpoint x = {}",
            s.pos[0]
        );
    }

    #[test]
    fn heading_takes_short_arc() {
        let mut t = RemoteTrack::new();
        let deg = std::f32::consts::PI / 180.0;
        // 170 deg -> -170 deg must pass through 180 deg, not 0 deg.
        t.push(
            sample(0.0, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], 170.0 * deg),
            0.0,
        );
        t.push(
            sample(50.0, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], -170.0 * deg),
            50.0,
        );
        // Quarter of the way: 175 deg.
        let shown = t.sample_at(112.5);
        let Shown::Interpolated(s) = shown else {
            panic!("expected interpolated, got {shown:?}");
        };
        assert!(
            (s.heading - 175.0 * deg).abs() < 0.02,
            "quarter heading = {} deg",
            s.heading / deg
        );
        // Halfway: 180 deg (the short arc), not 0 deg.
        let shown = t.sample_at(125.0);
        let Shown::Interpolated(s) = shown else {
            panic!("expected interpolated, got {shown:?}");
        };
        assert!(
            (s.heading.abs() - std::f32::consts::PI).abs() < 0.02,
            "mid heading = {} deg",
            s.heading / deg
        );
    }

    #[test]
    fn extrapolates_then_holds() {
        let mut t = RemoteTrack::new();
        let vel = [1.0, 0.0, 0.0];
        t.push(sample(0.0, [0.0, 0.0, 0.0], vel, 0.0), 0.0);
        // Delay 100 ms: showing t=50 means now = 150.
        let shown = t.sample_at(150.0);
        let Shown::Extrapolated(s) = shown else {
            panic!("expected extrapolated, got {shown:?}");
        };
        assert!(
            (s.pos[0] - 0.05).abs() < 1e-3,
            "extrapolated x = {}",
            s.pos[0]
        );
        // 400 ms past the sample: held at the 250 ms position (0.25 m).
        let shown = t.sample_at(500.0);
        let Shown::Held(s) = shown else {
            panic!("expected held, got {shown:?}");
        };
        assert!((s.pos[0] - 0.25).abs() < 1e-3, "held x = {}", s.pos[0]);
        // Holding stays put.
        let later = pos_of(t.sample_at(900.0));
        assert!(
            (later[0] - 0.25).abs() < 1e-3,
            "held x moved to {}",
            later[0]
        );
    }

    #[test]
    fn delay_grows_on_late_samples_and_shrinks_back() {
        let mut t = RemoteTrack::new();
        // Late phase: samples 50 ms apart, arriving 100 + late ms after their
        // server time, with `late` cycling 30/60/90/120 ms. The deviations
        // drive the jitter to ~45, so the delay is raised to ~140 ms
        // (never above 250).
        let mut max_delay = t.delay_ms();
        for k in 0..40i64 {
            let t_ms = k as f64 * 50.0;
            let late = 30.0 + (k % 4) as f64 * 30.0;
            t.push(
                sample(t_ms, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], 0.0),
                t_ms + 100.0 + late,
            );
            max_delay = max_delay.max(t.delay_ms());
            assert!(t.delay_ms() <= DELAY_MAX_MS + 1e-9, "delay above 250");
        }
        assert!(
            max_delay > DELAY_MIN_MS + 0.5,
            "delay never grew past {max_delay}"
        );
        // On-time phase: 10 s of server time with arrivals exactly on time
        // (delay >= 100 means arrival <= t + delay): the delay shrinks back
        // to its 100 ms floor.
        let mut now = 40.0 * 50.0;
        for _ in 0..200 {
            now += 50.0;
            t.push(
                sample(now, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], 0.0),
                now + 100.0,
            );
        }
        assert!(
            (t.delay_ms() - DELAY_MIN_MS).abs() < 1e-6,
            "delay did not return to 100: {}",
            t.delay_ms()
        );
    }

    #[test]
    fn resume_blends_without_jump() {
        let mut t = RemoteTrack::new();
        // Two still samples, then a long gap: the track extrapolates/holds at
        // the origin.
        t.push(sample(0.0, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], 0.0), 0.0);
        t.push(sample(50.0, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], 0.0), 50.0);
        let shown = t.sample_at(400.0);
        assert!(
            matches!(shown, Shown::Extrapolated(_) | Shown::Held(_)),
            "expected extrapolated or held, got {shown:?}"
        );
        // Samples resume 10 m away.
        t.push(sample(300.0, [10.0, 0.0, 0.0], [0.0, 0.0, 0.0], 0.0), 400.0);
        t.push(sample(350.0, [10.0, 0.0, 0.0], [0.0, 0.0, 0.0], 0.0), 450.0);
        // now = 450 -> ts = 350: exactly the newest sample, interpolated.
        let shown = t.sample_at(450.0);
        let Shown::Interpolated(s) = shown else {
            panic!("expected interpolated, got {shown:?}");
        };
        // The first frame after resuming moves less than 10 % of the 10 m gap.
        assert!(
            s.pos[0].abs() < 1.0,
            "resume jumped to {} (gap 10 m)",
            s.pos[0]
        );
    }
}

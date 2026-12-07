//! Lag compensation: the server keeps 1 s of
//! every player's states, rewinds the victim to the shooter's view time
//! (capped at 250 ms) and tests the shot ray against a capsule.
//!
//! The z axis is up; positions are feet positions in metres.

use std::collections::HashMap;
use std::collections::VecDeque;

/// One recorded state per tick: (tick, position, flags).
type Entry = (u32, [f32; 3], u16);

/// Ticks kept per player: 20 ticks = 1 s at 20 Hz.
const KEEP_TICKS: usize = 20;
/// Rewind cap in ticks: 5 ticks = 250 ms.
const REWIND_CAP_TICKS: f64 = 5.0;
/// Hit tolerance added to the capsule radius, in metres.
const HIT_TOLERANCE: f32 = 0.25;

pub struct History {
    per_player: HashMap<u16, VecDeque<Entry>>,
}

impl History {
    pub fn new() -> Self {
        Self {
            per_player: HashMap::new(),
        }
    }

    /// Records one state; keeps the last 20 ticks (1 s).
    pub fn record(&mut self, tick: u32, net_id: u16, pos: [f32; 3], flags: u16) {
        let q = self.per_player.entry(net_id).or_default();
        q.push_back((tick, pos, flags));
        while q.len() > KEEP_TICKS {
            q.pop_front();
        }
    }

    /// Drops everything recorded for one player (it left the server).
    pub fn remove(&mut self, net_id: u16) {
        self.per_player.remove(&net_id);
    }

    /// The position and flags at `tick`, linear between ticks. Outside the
    /// recorded window it returns the nearest end.
    pub fn position_at(&self, net_id: u16, tick: f64) -> Option<([f32; 3], u16)> {
        let q = self.per_player.get(&net_id)?;
        let first = q.front()?;
        let last = q.back()?;
        if tick <= first.0 as f64 {
            return Some((first.1, first.2));
        }
        if tick >= last.0 as f64 {
            return Some((last.1, last.2));
        }
        for i in 0..q.len() - 1 {
            let a = &q[i];
            let b = &q[i + 1];
            if (a.0 as f64) <= tick && tick <= (b.0 as f64) {
                let span = (b.0 as f64) - (a.0 as f64);
                if span <= 0.0 {
                    return Some((a.1, a.2));
                }
                let u = ((tick - (a.0 as f64)) / span) as f32;
                let pos = [
                    a.1[0] + (b.1[0] - a.1[0]) * u,
                    a.1[1] + (b.1[1] - a.1[1]) * u,
                    a.1[2] + (b.1[2] - a.1[2]) * u,
                ];
                let flags = if u < 0.5 { a.2 } else { b.2 };
                return Some((pos, flags));
            }
        }
        Some((last.1, last.2))
    }
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

/// (radius, height) for a player's flags. A vehicle capsule wins over
/// crouching; z is up and the position is the feet.
pub fn capsule_for(flags: u16) -> (f32, f32) {
    if flags & mm_protocol::Flags::IN_VEHICLE != 0 {
        (0.8, 1.5)
    } else if flags & mm_protocol::Flags::CROUCHING != 0 {
        (0.35, 1.2)
    } else {
        (0.35, 1.8)
    }
}

/// Ray (origin, unit direction) against a vertical capsule standing on
/// `foot`. Returns the hit distance along the ray, or `None`.
pub fn ray_capsule(
    origin: [f32; 3],
    dir: [f32; 3],
    foot: [f32; 3],
    radius: f32,
    height: f32,
) -> Option<f32> {
    // Capsule axis: from fc (bottom sphere centre) to tc (top sphere centre).
    let fc = [foot[0], foot[1], foot[2] + radius];
    let tc = [foot[0], foot[1], foot[2] + (height - radius).max(radius)];
    let mut best: Option<f32> = None;
    // Ray vs the two spheres.
    best = sooner(best, ray_sphere(origin, dir, fc, radius));
    best = sooner(best, ray_sphere(origin, dir, tc, radius));
    // Ray vs the infinite cylinder around the axis, clipped to the slab
    // between fc.z and tc.z.
    let dx = dir[0];
    let dy = dir[1];
    let ox = origin[0] - fc[0];
    let oy = origin[1] - fc[1];
    let a = dx * dx + dy * dy;
    let b = 2.0 * (ox * dx + oy * dy);
    let c = ox * ox + oy * oy - radius * radius;
    let t_cyl = if a < 1e-12 {
        // Vertical ray: inside the radius means it hits wherever the slab is.
        if c <= 0.0 {
            slab_interval(origin, dir, fc[2], tc[2]).map(|(lo, _)| lo.max(0.0))
        } else {
            None
        }
    } else {
        let disc = b * b - 4.0 * a * c;
        if disc < 0.0 {
            None
        } else {
            let sq = disc.sqrt();
            let t0 = (-b - sq) / (2.0 * a);
            let t1 = (-b + sq) / (2.0 * a);
            if t1 < 0.0 {
                // Entirely behind the ray.
                None
            } else {
                slab_interval(origin, dir, fc[2], tc[2]).and_then(|(zin, zout)| {
                    let lo = t0.max(zin).max(0.0);
                    let hi = t1.min(zout);
                    if lo <= hi { Some(lo) } else { None }
                })
            }
        }
    };
    best = sooner(best, t_cyl);
    best
}

fn sooner(a: Option<f32>, b: Option<f32>) -> Option<f32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) | (None, x) => x,
    }
}

/// Smallest non-negative root of |origin + t*dir - centre|^2 = radius^2.
fn ray_sphere(origin: [f32; 3], dir: [f32; 3], centre: [f32; 3], radius: f32) -> Option<f32> {
    let ox = origin[0] - centre[0];
    let oy = origin[1] - centre[1];
    let oz = origin[2] - centre[2];
    let b = 2.0 * (ox * dir[0] + oy * dir[1] + oz * dir[2]);
    let c = ox * ox + oy * oy + oz * oz - radius * radius;
    let disc = b * b - 4.0 * c; // dir is unit
    if disc < 0.0 {
        return None;
    }
    let sq = disc.sqrt();
    let t0 = (-b - sq) / 2.0;
    let t1 = (-b + sq) / 2.0;
    if t0 >= 0.0 {
        Some(t0)
    } else if t1 >= 0.0 {
        // Origin inside the sphere.
        Some(0.0)
    } else {
        None
    }
}

/// The t interval where the ray's z lies in [z0, z1]; `None` if never.
fn slab_interval(origin: [f32; 3], dir: [f32; 3], z0: f32, z1: f32) -> Option<(f32, f32)> {
    let (z0, z1) = (z0.min(z1), z0.max(z1));
    if dir[2].abs() < 1e-12 {
        if origin[2] >= z0 && origin[2] <= z1 {
            Some((f32::NEG_INFINITY, f32::INFINITY))
        } else {
            None
        }
    } else {
        let ta = (z0 - origin[2]) / dir[2];
        let tb = (z1 - origin[2]) / dir[2];
        Some((ta.min(tb), ta.max(tb)))
    }
}

/// Accepts a hit: rewinds the victim to `tick_at_view` (capped at 250 ms),
/// builds its capsule (+ 0.25 m tolerance) and tests the ray within
/// `max_range`.
pub fn accept_hit(
    h: &History,
    server_tick_now: f64,
    tick_at_view: u32,
    victim: u16,
    origin: [f32; 3],
    dir: [f32; 3],
    max_range: f32,
) -> bool {
    let t = (tick_at_view as f64).max(server_tick_now - REWIND_CAP_TICKS);
    let Some((pos, flags)) = h.position_at(victim, t) else {
        return false;
    };
    let (radius, height) = capsule_for(flags);
    match ray_capsule(origin, dir, pos, radius + HIT_TOLERANCE, height) {
        Some(dist) => dist <= max_range,
        None => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const STAND: u16 = 0;
    const CROUCH: u16 = 1 << 1;
    const VEHICLE: u16 = 1 << 3;

    #[test]
    fn ray_hits_standing_capsule() {
        // Capsule at (10, 0, 0), radius 0.35, height 1.8; ray from (0,0,0.9)
        // along +x hits its side at 10 - 0.35 = 9.65 m.
        let hit = ray_capsule(
            [0.0, 0.0, 0.9],
            [1.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            0.35,
            1.8,
        );
        let d = hit.expect("should hit");
        assert!((d - 9.65).abs() < 1e-3, "hit distance {d}");
    }

    #[test]
    fn ray_misses_beside() {
        // Same capsule, ray 3 m to the side: no hit.
        let hit = ray_capsule(
            [0.0, 3.0, 0.9],
            [1.0, 0.0, 0.0],
            [10.0, 0.0, 0.0],
            0.35,
            1.8,
        );
        assert!(hit.is_none(), "unexpected hit {hit:?}");
        // And above the capsule: no hit.
        let hit = ray_capsule(
            [10.0, 0.0, 5.0],
            [0.0, 0.0, -1.0],
            [10.0, 0.0, 0.0],
            0.35,
            1.8,
        );
        // Straight down onto the top sphere: hits at 5 - 1.8 = 3.2 m.
        let d = hit.expect("vertical ray should hit the top");
        assert!((d - 3.2).abs() < 1e-3, "vertical hit distance {d}");
    }

    #[test]
    fn rewind_is_capped_at_250ms() {
        // The victim stood at (0,0,0) at tick 100 and moved 3 m along +y by
        // tick 108 (400 ms). Server now: tick 108.
        let mut h = History::new();
        h.record(100, 1, [0.0, 0.0, 0.0], STAND);
        for tick in 101..=108 {
            let y = 3.0 * (tick - 100) as f32 / 8.0;
            h.record(tick, 1, [0.0, y, 0.0], STAND);
        }
        // A shot claiming the view at tick 100 (the old place) is rewound to
        // tick 103 (250 ms cap): the victim is at (0, 1.125, 0). A ray aimed
        // at the old place (along +x at y = 0) misses; a ray aimed at the
        // capped position hits.
        let aimed_at_old = accept_hit(&h, 108.0, 100, 1, [-5.0, 0.0, 0.9], [1.0, 0.0, 0.0], 300.0);
        assert!(!aimed_at_old, "hit at the 400-ms-old place despite the cap");
        let aimed_at_capped = accept_hit(
            &h,
            108.0,
            103,
            1,
            [-5.0, 1.125, 0.9],
            [1.0, 0.0, 0.0],
            300.0,
        );
        assert!(aimed_at_capped, "miss at the capped (250 ms) place");
    }

    #[test]
    fn crouch_is_lower() {
        assert_eq!(capsule_for(STAND), (0.35, 1.8));
        assert_eq!(capsule_for(CROUCH), (0.35, 1.2));
        assert_eq!(capsule_for(VEHICLE), (0.8, 1.5));
        // A crouching player in a vehicle uses the vehicle capsule.
        assert_eq!(capsule_for(CROUCH | VEHICLE), (0.8, 1.5));
    }

    #[test]
    fn history_keeps_one_second_and_interpolates() {
        let mut h = History::new();
        for tick in 0..30u32 {
            h.record(tick, 1, [tick as f32, 0.0, 0.0], STAND);
        }
        // 30 records, cap 20: only the last 20 ticks remain.
        let q = h.per_player.get(&1).expect("player 1");
        assert_eq!(q.len(), 20);
        assert_eq!(q.front().expect("front").0, 10);
        // Linear between ticks 20 and 21.
        let (pos, _) = h.position_at(1, 20.5).expect("position");
        assert!((pos[0] - 20.5).abs() < 1e-3, "interpolated x = {}", pos[0]);
        // Outside the window: nearest end.
        let (pos, _) = h.position_at(1, 5.0).expect("position");
        assert_eq!(pos[0], 10.0);
        let (pos, _) = h.position_at(1, 99.0).expect("position");
        assert_eq!(pos[0], 29.0);
    }
}

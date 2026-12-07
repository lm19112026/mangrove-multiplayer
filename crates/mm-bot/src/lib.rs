//! The headless bot: every bot is one [`ClientNet`] running in a pool
//! thread (up to 16 bots per thread). A bot says `Hello`, then sends
//! `PlayerState` at 20 Hz along a route (circle or recorded file), tracks
//! its server clock from `ServerTime` messages, and records what it receives
//! about bot 0 for the latency acceptance test.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mm_net::sim::{LinkProfile, SimProxy};
use mm_net::{ClientEvent, ClientNet, PROTOCOL_ID};
use mm_protocol::{self as mp, Flags, PlayerState, Reliable, Unreliable, quant};
use mm_sim::clock::ClockSync;

/// One server tick.
const TICK: Duration = Duration::from_millis(50);
/// One pool round.
const ROUND: Duration = Duration::from_millis(5);
/// Bots per pool thread.
const BOTS_PER_THREAD: usize = 16;
/// Circle walking speed, m/s.
const CIRCLE_SPEED_MS: f32 = 1.5;
/// Bot `i` stands this far along +x from the origin, in metres.
const BOT_SPACING_M: f32 = 50.0;

// ---------------------------------------------------------------- routes

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoutePoint {
    pub t_ms: f64,
    /// Millimetres.
    pub pos: [i32; 3],
    /// Centimetres per second.
    pub vel: [i32; 3],
    /// Radians.
    pub heading: f32,
    /// 0.0..=1.0.
    pub blend: f32,
}

#[derive(Clone, Debug)]
pub enum Route {
    /// A circle of `radius_m` around the bot's own centre, at 1.5 m/s.
    Circle { radius_m: f32 },
    /// A recorded route (JSONL), replayed in a loop.
    File { points: Vec<RoutePoint> },
}

impl Route {
    /// Loads a JSONL route file: one `{"t_ms":..,"pos":[..],"vel":[..],
    /// "heading":..,"blend":..}` object per line.
    pub fn file(path: &Path) -> std::io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let mut points = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(p) = parse_point(line) {
                points.push(p);
            }
        }
        if points.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("no route points in {}", path.display()),
            ));
        }
        Ok(Route::File { points })
    }

    /// Position (mm), velocity (cm/s), heading (rad) and blend (0..1) at
    /// `t` after the start, around `center` (mm).
    pub fn at(&self, t: Duration, center: [i32; 3]) -> ([i32; 3], [i16; 3], f32, f32) {
        match self {
            Route::Circle { radius_m } => {
                let t_s = t.as_secs_f32();
                // Angular rate v/R: one lap takes 2*pi*R/v (1.5 m/s on a
                // 20 m circle is ~84 s).
                let omega = CIRCLE_SPEED_MS / radius_m.max(0.001);
                let th = omega * t_s;
                let r_mm = radius_m * 1000.0;
                let pos = [
                    center[0] + (r_mm * th.cos()) as i32,
                    center[1] + (r_mm * th.sin()) as i32,
                    center[2],
                ];
                let vel = [
                    (-CIRCLE_SPEED_MS * th.sin() * 100.0).round() as i16,
                    (CIRCLE_SPEED_MS * th.cos() * 100.0).round() as i16,
                    0,
                ];
                (pos, vel, th + std::f32::consts::FRAC_PI_2, 1.0)
            }
            Route::File { points } => {
                let (pos, vel, heading, blend) = file_at(points, t.as_secs_f64() * 1000.0);
                (
                    [center[0] + pos[0], center[1] + pos[1], center[2] + pos[2]],
                    vel,
                    heading,
                    blend,
                )
            }
        }
    }
}

/// Replays recorded points, looping; interpolates between them.
fn file_at(points: &[RoutePoint], t_ms: f64) -> ([i32; 3], [i16; 3], f32, f32) {
    if points.len() == 1 {
        let p = &points[0];
        return (
            p.pos,
            [p.vel[0] as i16, p.vel[1] as i16, p.vel[2] as i16],
            p.heading,
            p.blend,
        );
    }
    let total = points[points.len() - 1].t_ms;
    let t = if total <= 0.0 {
        0.0
    } else {
        t_ms.rem_euclid(total)
    };
    // Find the segment.
    let mut i = 0;
    while i + 1 < points.len() && points[i + 1].t_ms <= t {
        i += 1;
    }
    let a = &points[i];
    // The segment's end (the last point ends its own segment).
    let b = points[(i + 1).min(points.len() - 1)];
    let span = b.t_ms - a.t_ms;
    if span <= 0.0 || t >= b.t_ms {
        return (
            a.pos,
            [a.vel[0] as i16, a.vel[1] as i16, a.vel[2] as i16],
            a.heading,
            a.blend,
        );
    }
    let u = ((t - a.t_ms) / span) as f32;
    let lerp3 = |x: [i32; 3], y: [i32; 3]| -> [i32; 3] {
        [
            (x[0] as f32 + (y[0] as f32 - x[0] as f32) * u).round() as i32,
            (x[1] as f32 + (y[1] as f32 - x[1] as f32) * u).round() as i32,
            (x[2] as f32 + (y[2] as f32 - x[2] as f32) * u).round() as i32,
        ]
    };
    let heading = a.heading + mm_sim::interp::wrap_angle(b.heading - a.heading) * u;
    (
        lerp3(a.pos, b.pos),
        [
            (a.vel[0] as f32 + (b.vel[0] as f32 - a.vel[0] as f32) * u).round() as i16,
            (a.vel[1] as f32 + (b.vel[1] as f32 - a.vel[1] as f32) * u).round() as i16,
            (a.vel[2] as f32 + (b.vel[2] as f32 - a.vel[2] as f32) * u).round() as i16,
        ],
        heading,
        a.blend + (b.blend - a.blend) * u,
    )
}

/// Parses one JSONL route line (our own fixed format, no serde needed).
fn parse_point(line: &str) -> Option<RoutePoint> {
    let t_ms = json_num(line, "t_ms")?;
    let pos = json_arr3(line, "pos")?;
    let vel = json_arr3(line, "vel")?;
    let heading = json_num(line, "heading").unwrap_or(0.0);
    let blend = json_num(line, "blend").unwrap_or(1.0);
    Some(RoutePoint {
        t_ms,
        pos: [pos[0] as i32, pos[1] as i32, pos[2] as i32],
        vel: [vel[0] as i32, vel[1] as i32, vel[2] as i32],
        heading: heading as f32,
        blend: blend as f32,
    })
}

fn json_num(line: &str, key: &str) -> Option<f64> {
    let start = line.find(&format!("\"{key}\":"))? + key.len() + 3;
    let rest = line.get(start..)?;
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    rest[..end].trim().parse().ok()
}

fn json_arr3(line: &str, key: &str) -> Option<[f64; 3]> {
    let start = line.find(&format!("\"{key}\":"))? + key.len() + 3;
    let rest = line.get(start..)?;
    let open = rest.find('[')? + 1;
    let close = rest[open..].find(']')? + open;
    let inner = rest.get(open..close)?;
    let mut it = inner.split(',');
    let x: f64 = it.next()?.trim().parse().ok()?;
    let y: f64 = it.next()?.trim().parse().ok()?;
    let z: f64 = it.next()?.trim().parse().ok()?;
    Some([x, y, z])
}

/// Writes a circle route: `--write-circle PATH --radius R --seconds S`.
pub fn write_circle(path: &Path, radius_m: f32, seconds: f64) -> std::io::Result<()> {
    let steps = (seconds * 20.0).round().max(1.0) as usize;
    let mut out = String::with_capacity(steps * 96);
    for i in 0..=steps {
        let t_s = i as f64 / 20.0;
        let th = (CIRCLE_SPEED_MS as f64 * t_s / radius_m as f64) as f32;
        let r_mm = radius_m * 1000.0;
        let pos = [(r_mm * th.cos()) as i32, (r_mm * th.sin()) as i32, 0];
        let vel = [
            (-CIRCLE_SPEED_MS * th.sin() * 100.0).round() as i32,
            (CIRCLE_SPEED_MS * th.cos() * 100.0).round() as i32,
            0,
        ];
        out.push_str(&format!(
            "{{\"t_ms\":{:.1},\"pos\":{},\"vel\":{},\"heading\":{:.6},\"blend\":1.0}}\n",
            t_s * 1000.0,
            fmt_arr(&pos),
            fmt_arr(&vel),
            th + std::f32::consts::FRAC_PI_2,
        ));
    }
    std::fs::write(path, out)
}

fn fmt_arr(a: &[i32; 3]) -> String {
    format!("[{},{},{}]", a[0], a[1], a[2])
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// record/replay round trip: a written route parses back to the
    /// same positions within the 0.3 m.
    #[test]
    fn write_route_round_trips() {
        let seen = vec![
            Seen {
                net_id: 1,
                t_ms: 0.0,
                pos: [1.0, 2.0, 3.0],
                vel: [0.5, 0.0, 0.0],
                heading: 0.5,
                blend: 1.0,
                arrival_ms: 0.0,
            },
            Seen {
                net_id: 1,
                t_ms: 50.0,
                pos: [1.025, 2.0, 3.0],
                vel: [0.5, 0.0, 0.0],
                heading: 0.5,
                blend: 1.0,
                arrival_ms: 50.0,
            },
        ];
        let dir = std::env::temp_dir().join(format!("mm-bot-route-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("player1.jsonl");
        write_route(&path, &seen).expect("write");
        let route = Route::file(&path).expect("read back");
        let Route::File { points } = &route else {
            panic!("not a file route");
        };
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].pos, [1000, 2000, 3000]);
        assert_eq!(points[1].pos, [1025, 2000, 3000]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn walk_route(offset_ms: f64, lift_m: f32) -> Route {
        // A walk along x at 1.5 m/s, then a turn along y, 20 s, 50 ms steps.
        let points = (0..=400)
            .map(|i| {
                let t = i as f64 * 50.0;
                let s = (i as f32) * 0.05 + (offset_ms / 1000.0) as f32;
                let (x, y) = if s < 10.0 {
                    (1.5 * s, 0.0)
                } else {
                    (15.0, 1.5 * (s - 10.0))
                };
                RoutePoint {
                    t_ms: t,
                    pos: [
                        (x * 1000.0) as i32,
                        (y * 1000.0) as i32,
                        (lift_m * 1000.0) as i32,
                    ],
                    vel: [150, 0, 0],
                    heading: 0.0,
                    blend: 1.0,
                }
            })
            .collect();
        Route::File { points }
    }

    /// A recorded route has absolute server times; `write_route` rebases
    /// them so the replay (which loops over `0..last t_ms`) works.
    #[test]
    fn write_route_rebases_the_times() {
        let seen: Vec<Seen> = (0..3)
            .map(|i| Seen {
                net_id: 1,
                t_ms: 12_345.0 + 50.0 * i as f64,
                pos: [i as f32, 0.0, 0.0],
                vel: [0.0; 3],
                heading: 0.0,
                blend: 1.0,
                arrival_ms: 0.0,
            })
            .collect();
        let dir = std::env::temp_dir().join(format!("mm-bot-rebase-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("r.jsonl");
        write_route(&path, &seen).unwrap();
        let Route::File { points } = Route::file(&path).unwrap() else {
            panic!("not a file route");
        };
        assert_eq!(points[0].t_ms, 0.0);
        assert_eq!(points[2].t_ms, 100.0);
        // The replay at 50 ms is the second sample, not extrapolated junk.
        let (pos, _, _, _) = Route::File { points }.at(Duration::from_millis(50), [0, 0, 0]);
        assert_eq!(pos, [1000, 0, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Replay interpolates between recorded points (it used to hold the
    /// earlier point: the segment end was the segment start).
    #[test]
    fn replay_interpolates() {
        let r = walk_route(0.0, 0.0);
        // Halfway between the points at 0 and 50 ms: 1.5 m/s * 25 ms.
        let (pos, _, _, _) = r.at(Duration::from_millis(25), [0, 0, 0]);
        assert_eq!(pos, [38, 0, 0]); // 37.5 mm, rounded
    }

    /// The comparison finds the same walk, recorded starting 120 ms further
    /// in (best shift -120 ms), with ~0 error; a walk lifted 2 m (no time shift can hide that) shows its 2 m.
    #[test]
    fn compare_finds_the_shift_and_the_error() {
        let a = walk_route(0.0, 0.0);
        let same = compare_routes(&a, &walk_route(0.0, 0.0), 500.0).unwrap();
        assert!(same.max_m < 0.01 && same.mean_m < 0.01, "{same:?}");
        let later = compare_routes(&a, &walk_route(120.0, 0.0), 500.0).unwrap();
        assert!((later.shift_ms + 120.0).abs() <= 10.0, "{later:?}");
        assert!(later.max_m < 0.3, "{later:?}");
        let off = compare_routes(&a, &walk_route(0.0, 2.0), 500.0).unwrap();
        assert!((off.mean_m - 2.0).abs() < 0.3, "{off:?}");
        // A circle is not a file route.
        assert!(compare_routes(&a, &Route::Circle { radius_m: 5.0 }, 500.0).is_none());
    }
}

/// check: how far apart two routes are at the same times.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RouteCompare {
    /// The time shift of `b` against `a` (ms) that fits best.
    pub shift_ms: f64,
    pub mean_m: f64,
    pub max_m: f64,
    pub samples: usize,
}

/// Compares two route files sample by sample (every 50 ms over the
/// shorter route's length, minus the shift range). A recording starts
/// when the first snapshot arrives, so `b` may start a little later or
/// earlier than `a`: the shift in `-max_shift_ms..=max_shift_ms` (10 ms
/// steps) with the smallest mean error is used.
pub fn compare_routes(a: &Route, b: &Route, max_shift_ms: f64) -> Option<RouteCompare> {
    let (Route::File { points: pa }, Route::File { points: pb }) = (a, b) else {
        return None;
    };
    let len = pa.last()?.t_ms.min(pb.last()?.t_ms) - max_shift_ms;
    if len <= 0.0 {
        return None;
    }
    let pos_m = |route: &Route, t_ms: f64| {
        let p = route
            .at(Duration::from_secs_f64(t_ms.max(0.0) / 1000.0), [0, 0, 0])
            .0;
        [
            p[0] as f64 / 1000.0,
            p[1] as f64 / 1000.0,
            p[2] as f64 / 1000.0,
        ]
    };
    let mut best: Option<RouteCompare> = None;
    let mut shift = -max_shift_ms;
    while shift <= max_shift_ms {
        let (mut sum, mut max, mut n) = (0.0f64, 0.0f64, 0usize);
        let mut t = max_shift_ms;
        while t <= len {
            let (pa_m, pb_m) = (pos_m(a, t), pos_m(b, t + shift));
            let d = ((pa_m[0] - pb_m[0]).powi(2)
                + (pa_m[1] - pb_m[1]).powi(2)
                + (pa_m[2] - pb_m[2]).powi(2))
            .sqrt();
            sum += d;
            max = max.max(d);
            n += 1;
            t += 50.0;
        }
        if n > 0 {
            let mean = sum / n as f64;
            if best.is_none_or(|b| mean < b.mean_m) {
                best = Some(RouteCompare {
                    shift_ms: shift,
                    mean_m: mean,
                    max_m: max,
                    samples: n,
                });
            }
        }
        shift += 10.0;
    }
    best
}

// ---------------------------------------------------------------- stats

/// Shared bot statistics (per-bot snapshot counts, connections, RTT).
pub struct BotStats {
    snapshots: Vec<AtomicU64>,
    connected: AtomicU64,
    /// When each bot's `Welcome` arrived, in µs since this struct was born.
    connected_at: Vec<AtomicU64>,
    rtt_sum_x1000: AtomicU64,
    rtt_samples: AtomicU64,
    born: Instant,
}

impl BotStats {
    pub fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            snapshots: (0..count).map(|_| AtomicU64::new(0)).collect(),
            connected: AtomicU64::new(0),
            connected_at: (0..count).map(|_| AtomicU64::new(0)).collect(),
            rtt_sum_x1000: AtomicU64::new(0),
            rtt_samples: AtomicU64::new(0),
            born: Instant::now(),
        })
    }

    pub fn snapshots(&self, bot: usize) -> u64 {
        self.snapshots
            .get(bot)
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    pub fn connected(&self) -> u64 {
        self.connected.load(Ordering::Relaxed)
    }

    /// When bot `bot` connected, in µs since the pool started.
    pub fn connected_at_us(&self, bot: usize) -> u64 {
        self.connected_at
            .get(bot)
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }

    fn mark_connected(&self, bot: usize) {
        self.connected.fetch_add(1, Ordering::Relaxed);
        if let Some(c) = self.connected_at.get(bot) {
            c.store(self.born.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }

    /// The mean RTT in milliseconds over all samples so far.
    pub fn mean_rtt_ms(&self) -> f64 {
        let n = self.rtt_samples.load(Ordering::Relaxed);
        if n == 0 {
            0.0
        } else {
            self.rtt_sum_x1000.load(Ordering::Relaxed) as f64 / 1000.0 / n as f64
        }
    }

    fn add_snapshot(&self, bot: usize) {
        if let Some(c) = self.snapshots.get(bot) {
            c.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn add_rtt(&self, ms: f64) {
        self.rtt_sum_x1000
            .fetch_add((ms * 1000.0).round() as u64, Ordering::Relaxed);
        self.rtt_samples.fetch_add(1, Ordering::Relaxed);
    }
}

/// What one bot received about bot 0 (for ).
#[derive(Clone, Copy, Debug)]
pub struct Seen {
    pub net_id: u16,
    /// The sample's server time (`tick * 50 ms`).
    pub t_ms: f64,
    /// Metres.
    pub pos: [f32; 3],
    /// Metres per second.
    pub vel: [f32; 3],
    pub heading: f32,
    pub blend: f32,
    /// This bot's server time when the snapshot arrived.
    pub arrival_ms: f64,
}

/// Writes a `Seen` list as a route JSONL (the same `RoutePoint` format
/// `Route::file` reads): one `{"t_ms":..,"pos":[..],"vel":[..],
/// "heading":..,"blend":..}` object per line, position in metres and
/// velocity in m/s converted to the wire units; times are rebased to the
/// first sample (0 ms).
pub fn write_route(path: &Path, seen: &[Seen]) -> std::io::Result<()> {
    let mut out = String::with_capacity(seen.len() * 96);
    // A route file starts at t = 0 (the replay loops over `0..last t_ms`);
    // the recorded times are absolute server times, so rebase them.
    let t0 = seen.first().map_or(0.0, |s| s.t_ms);
    for s in seen {
        let pos_mm = [
            (s.pos[0] * 1000.0).round() as i32,
            (s.pos[1] * 1000.0).round() as i32,
            (s.pos[2] * 1000.0).round() as i32,
        ];
        let vel_cms = [
            (s.vel[0] * 100.0).round() as i32,
            (s.vel[1] * 100.0).round() as i32,
            (s.vel[2] * 100.0).round() as i32,
        ];
        out.push_str(&format!(
            "{{\"t_ms\":{:.1},\"pos\":{},\"vel\":{},\"heading\":{:.6},\"blend\":{:.3}}}\n",
            s.t_ms - t0,
            fmt_arr(&pos_mm),
            fmt_arr(&vel_cms),
            s.heading,
            s.blend,
        ));
    }
    std::fs::write(path, out)
}

// ---------------------------------------------------------------- bots

#[derive(Clone)]
pub struct BotConfig {
    pub server: SocketAddr,
    pub count: usize,
    /// The default route for every bot.
    pub route: Route,
    /// The default link profile; `None` connects directly.
    pub profile: Option<LinkProfile>,
    /// Per-bot overrides `(route, profile)`, indexed by bot id; `None` uses
    /// the defaults. Needed by (one bot through a bad link).
    pub overrides: Vec<Option<(Route, Option<LinkProfile>)>>,
    /// record what bot 0 (the first bot, net id 1) sends, for the
    /// `--record-player` option.
    pub record_player: bool,
}

struct Bot {
    idx: usize,
    net: ClientNet,
    net_id: Option<u16>,
    /// Learned from the `PlayerJoined` of "bot0".
    bot0_net_id: Option<u16>,
    seq: u32,
    t_start: Instant,
    next_send: Instant,
    clock: ClockSync,
    /// Events received while the bot was still handshaking (the pending arm
    /// must not swallow them: `PlayerJoined` rides in the same batch as
    /// `Welcome`). Processed before the next update's events.
    carry: Vec<ClientEvent>,
}

/// Starts `cfg.count` bots on pool threads and returns the handle.
pub fn run_bots(cfg: BotConfig) -> BotHandle {
    let stats = BotStats::new(cfg.count);
    let seen: Arc<RwLock<Vec<Vec<Seen>>>> =
        Arc::new(RwLock::new((0..cfg.count).map(|_| Vec::new()).collect()));
    // what every bot receives about bot 0 (its walk), for the
    // `--record-player` option. Recorded even without overrides.
    let player_seen: Arc<RwLock<Vec<Seen>>> = Arc::new(RwLock::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let mut proxies: Vec<SimProxy> = Vec::new();
    let mut handles: Vec<JoinHandle<()>> = Vec::new();
    // The proxy listens on loopback: clients connect to this exact address,
    // and a `0.0.0.0` bind would make netcode's client socket answer from a
    // different source than the connected peer.
    let any_port: SocketAddr = ([127, 0, 0, 1], 0).into();

    // One link simulator per bot when a profile is active. A per-bot
    // override wins over the default profile; `None` inherits the default.
    let mut targets = Vec::with_capacity(cfg.count);
    for i in 0..cfg.count {
        let profile = cfg
            .overrides
            .get(i)
            .and_then(|o| o.as_ref())
            .and_then(|(_, p)| *p)
            .or(cfg.profile);
        let target = match profile {
            Some(p) => match SimProxy::start(any_port, cfg.server, p) {
                Ok(proxy) => {
                    let addr = proxy.listen();
                    proxies.push(proxy);
                    addr
                }
                Err(_) => cfg.server,
            },
            None => cfg.server,
        };
        targets.push(target);
    }

    let mut i = 0;
    while i < targets.len() {
        let end = (i + BOTS_PER_THREAD).min(targets.len());
        let specs: Vec<(usize, SocketAddr)> = targets[i..end]
            .iter()
            .enumerate()
            .map(|(j, &addr)| (i + j, addr))
            .collect();
        let cfg_t = cfg.clone();
        let stats_t = Arc::clone(&stats);
        let seen_t = Arc::clone(&seen);
        let player_seen_t = Arc::clone(&player_seen);
        let stop_t = Arc::clone(&stop);
        let name = format!("mm-bot-pool-{i}");
        let spawned = std::thread::Builder::new()
            .name(name)
            .spawn(move || pool_thread(specs, cfg_t, stats_t, seen_t, player_seen_t, stop_t));
        match spawned {
            Ok(h) => handles.push(h),
            Err(_) => break,
        }
        i = end;
    }

    BotHandle {
        stats,
        seen,
        player_seen,
        stop,
        proxies,
        handles,
    }
}

/// One bot slot: still handshaking, connected and running, or dead.
///
/// Pending bots are pumped every round (like active bots), so an early bot
/// in a chunk does not miss snapshots while the thread finishes connecting
/// the rest. Otherwise its receive buffer overflows and it loses ~12 % of
/// the snapshots.
enum Slot {
    Dead,
    Pending {
        idx: usize,
        net: ClientNet,
        hello_sent: bool,
        deadline: Instant,
        carry: Vec<ClientEvent>,
    },
    Active(Bot),
}

fn pool_thread(
    specs: Vec<(usize, SocketAddr)>,
    cfg: BotConfig,
    stats: Arc<BotStats>,
    seen: Arc<RwLock<Vec<Vec<Seen>>>>,
    player_seen: Arc<RwLock<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
) {
    let mut slots: Vec<Option<Slot>> = specs
        .iter()
        .map(|&(idx, target)| {
            ClientNet::connect(target, idx as u64, PROTOCOL_ID)
                .ok()
                .map(|net| Slot::Pending {
                    idx,
                    net,
                    hello_sent: false,
                    deadline: Instant::now() + Duration::from_secs(3),
                    carry: Vec::new(),
                })
        })
        .collect();
    let mut round = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let dt = now - round;
        round = now;
        for slot in slots.iter_mut() {
            let Some(slot) = slot else { continue };
            if let Slot::Active(bot) = slot {
                bot_step(bot, &cfg, &stats, &seen, &player_seen, dt);
                continue;
            }
            let Slot::Pending {
                idx,
                mut net,
                hello_sent,
                deadline,
                mut carry,
            } = std::mem::replace(slot, Slot::Dead)
            else {
                continue;
            };
            let mut net_id = None;
            let mut hello_sent = hello_sent;
            if let Ok(events) = net.update(dt) {
                for ev in events {
                    match ev {
                        ClientEvent::Connected if !hello_sent => {
                            hello_sent = true;
                            net.send_reliable(&Reliable::Hello {
                                protocol: mp::PROTOCOL_VERSION,
                                name: format!("bot{idx}"),
                            });
                        }
                        ClientEvent::Reliable(Reliable::Welcome { net_id: id, .. }) => {
                            net_id = Some(id);
                        }
                        // Everything else belongs to the running bot; it
                        // must not be swallowed (PlayerJoined rides along
                        // with Welcome).
                        other => carry.push(other),
                    }
                }
            }
            let _ = net.flush();
            if let Some(id) = net_id {
                stats.mark_connected(idx);
                *slot = Slot::Active(Bot {
                    idx,
                    net,
                    net_id: Some(id),
                    bot0_net_id: None,
                    seq: 0,
                    t_start: Instant::now(),
                    next_send: Instant::now(),
                    clock: ClockSync::new(),
                    carry,
                });
            } else if Instant::now() < deadline {
                *slot = Slot::Pending {
                    idx,
                    net,
                    hello_sent,
                    deadline,
                    carry,
                };
            } else {
                *slot = Slot::Dead;
            }
        }
        std::thread::sleep(ROUND);
    }
}

fn center_of(idx: usize) -> [i32; 3] {
    [(idx as f32 * BOT_SPACING_M * 1000.0) as i32, 0, 0]
}

/// One pool round for one bot: receive, clock sync, record, send at 20 Hz.
fn bot_step(
    bot: &mut Bot,
    cfg: &BotConfig,
    stats: &BotStats,
    seen: &RwLock<Vec<Vec<Seen>>>,
    player_seen: &RwLock<Vec<Seen>>,
    dt: Duration,
) {
    let elapsed = bot.t_start.elapsed();
    let local_ms = elapsed.as_secs_f64() * 1000.0;

    // First the events carried over from the handshake round, then the new
    // ones; both go through the same match.
    let mut events = std::mem::take(&mut bot.carry);
    if let Ok(mut fresh) = bot.net.update(dt) {
        events.append(&mut fresh);
    }
    for ev in events {
        match ev {
            ClientEvent::Connected if bot.net_id.is_none() => {
                bot.net.send_reliable(&Reliable::Hello {
                    protocol: mp::PROTOCOL_VERSION,
                    name: format!("bot{}", bot.idx),
                });
            }
            ClientEvent::Reliable(Reliable::Welcome { net_id, .. }) => {
                if bot.net_id.is_none() {
                    stats.mark_connected(bot.idx);
                }
                bot.net_id = Some(net_id);
            }
            ClientEvent::Reliable(Reliable::PlayerJoined { net_id, name, .. })
                if name == "bot0" =>
            {
                bot.bot0_net_id = Some(net_id);
            }
            ClientEvent::Reliable(Reliable::ServerTime { tick, .. }) => {
                bot.clock.on_server_time(tick, bot.net.rtt_ms(), local_ms);
            }
            ClientEvent::Unreliable(Unreliable::Snapshot { tick, players, .. }) => {
                stats.add_snapshot(bot.idx);
                if let Some(b0) = bot.bot0_net_id
                    && let Some(s) = players.iter().find(|s| s.net_id == b0)
                {
                    let arrival_ms = bot.clock.server_tick_now(local_ms) * mm_sim::clock::TICK_MS;
                    let record = Seen {
                        net_id: s.net_id,
                        t_ms: tick as f64 * mm_sim::clock::TICK_MS,
                        pos: [
                            s.pos[0] as f32 / 1000.0,
                            s.pos[1] as f32 / 1000.0,
                            s.pos[2] as f32 / 1000.0,
                        ],
                        vel: [
                            quant::vel_from_i16(s.vel[0]),
                            quant::vel_from_i16(s.vel[1]),
                            quant::vel_from_i16(s.vel[2]),
                        ],
                        heading: quant::heading_from_u16(s.heading),
                        blend: quant::blend_from_u8(s.blend),
                        arrival_ms,
                    };
                    if let Ok(mut guard) = seen.write()
                        && let Some(list) = guard.get_mut(bot.idx)
                    {
                        list.push(record);
                    }
                    // every bot that sees bot 0 feeds the shared
                    // record of its walk (the `--record-player` option).
                    if cfg.record_player
                        && let Ok(mut guard) = player_seen.write()
                    {
                        guard.push(record);
                    }
                }
            }
            _ => {}
        }
    }

    if bot.net_id.is_some() {
        stats.add_rtt(bot.net.rtt_ms());
    }

    // Send the state at 20 Hz once connected.
    if let Some(net_id) = bot.net_id
        && Instant::now() >= bot.next_send
    {
        let route = cfg
            .overrides
            .get(bot.idx)
            .and_then(|o| o.as_ref())
            .map_or(&cfg.route, |(r, _)| r);
        let (pos, vel, heading, blend) = route.at(elapsed, center_of(bot.idx));
        bot.seq += 1;
        let state = PlayerState {
            net_id,
            seq: bot.seq,
            tick: 0,
            pos,
            heading: quant::heading_to_u16(heading),
            vel,
            blend: quant::blend_to_u8(blend),
            flags: Flags(0),
            model: bot.idx as u32,
            weapon: 0,
            vehicle: None,
        };
        bot.net.send_unreliable(&Unreliable::Player(state));
        bot.next_send += TICK;
        if Instant::now() - bot.next_send > Duration::from_millis(200) {
            // Stalled (thread starvation): resync to now.
            bot.next_send = Instant::now() + TICK;
        }
    }

    let _ = bot.net.flush();
}

/// A running bot pool.
pub struct BotHandle {
    pub stats: Arc<BotStats>,
    seen: Arc<RwLock<Vec<Vec<Seen>>>>,
    /// every snapshot about bot 0, from every bot that saw it.
    player_seen: Arc<RwLock<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    proxies: Vec<SimProxy>,
    handles: Vec<JoinHandle<()>>,
}

impl BotHandle {
    /// everything recorded about bot 0 (the shared player record),
    /// in arrival order.
    pub fn player_seen(&self) -> Vec<Seen> {
        self.player_seen.read().map_or(Vec::new(), |g| g.clone())
    }

    /// Everything bot `i` recorded about bot 0, in arrival order.
    pub fn seen(&self, i: usize) -> Vec<Seen> {
        self.seen
            .read()
            .map_or(Vec::new(), |g| g.get(i).cloned().unwrap_or_default())
    }

    /// Stops every bot thread and link simulator, then joins.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
        for proxy in self.proxies.drain(..) {
            proxy.stop();
        }
    }
}

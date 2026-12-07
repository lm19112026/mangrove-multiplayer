//! The 20 Hz server loop: net update, event handling, history
//! recording, interest-filtered snapshots, `ServerTime` heartbeats and flush.
//!
//! The exact tick order:
//! 1. sleep until the next 50 ms boundary,
//! 2. `net.update(dt)` and handle every event,
//! 3. `world.tick += 1`; record every player in the lag-comp history,
//! 4. one `Snapshot` per client (its bucket, within radius, excluding itself),
//! 5. every 20 ticks: `ServerTime` to everyone,
//! 6. `net.flush()`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as mpsc_mod;
use std::sync::mpsc::{Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mm_net::{ServerEvent, ServerNet};
use mm_protocol::{self as mp, NetId, Reliable, Unreliable};
use mm_sim::lagcomp;

use crate::interest;
use crate::validate::{self, Verdict};
use crate::vehicles;
use crate::world::{Player, World};

/// One server tick.
pub const TICK: Duration = Duration::from_millis(50);
/// Shots go out every tick; `ServerTime` every 20th.
const SERVERTIME_EVERY: u32 = 20;
/// The world state broadcasts every 20th tick too (1 Hz).
const WORLDSTATE_EVERY: u32 = 20;
/// The rate-limit window: 20 ticks = 1 s.
const RATE_WINDOW_TICKS: u32 = 20;
/// Chat: at most 5 per player per window.
const CHAT_MAX_PER_S: u32 = 5;
/// Shots: at most 10 per player per window.
const SHOT_MAX_PER_S: u32 = 10;
/// Shot range in metres.
const SHOT_MAX_RANGE_M: f32 = 300.0;
/// Damage of a hit (weapon tables come later).
const HIT_DAMAGE: u16 = 25;
/// the health every life starts with; four hits end it.
const MAX_HEALTH: u16 = 100;
/// `Shot.dir` components are scaled by this (like `VehicleState.rot`).
const DIR_SCALE: f32 = 32767.0;

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub bind: SocketAddr,
    pub max_clients: usize,
    /// Snapshot radius in metres.
    pub radius_m: f32,
}

/// Tick-time statistics, exported for the bot test.
#[derive(Default)]
pub struct ServerStats {
    pub ticks: AtomicU64,
    pub last_tick_us: AtomicU64,
    pub max_tick_us: AtomicU64,
}

impl ServerStats {
    /// `(ticks, last tick in µs, max tick in µs)`.
    pub fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.ticks.load(Ordering::Relaxed),
            self.last_tick_us.load(Ordering::Relaxed),
            self.max_tick_us.load(Ordering::Relaxed),
        )
    }
}

/// Commands from outside the server thread.
enum Admin {
    SetBucket {
        net_id: NetId,
        bucket: u32,
    },
    /// the world's time and weather.
    SetWorldState {
        hour: u8,
        minute: u8,
        weather: u32,
    },
}

/// A server running on its own thread.
pub struct RunningServer {
    /// The bound address (the configured one when it was not port 0).
    pub addr: SocketAddr,
    pub stats: Arc<ServerStats>,
    admin: Sender<Admin>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RunningServer {
    /// Admin: moves a player to another bucket.
    pub fn set_bucket(&self, net_id: NetId, bucket: u32) {
        let _ = self.admin.send(Admin::SetBucket { net_id, bucket });
    }

    /// Admin: sets the world's time and weather; the next broadcast
    /// carries it.
    pub fn set_world_state(&self, hour: u8, minute: u8, weather: u32) {
        let _ = self.admin.send(Admin::SetWorldState {
            hour,
            minute,
            weather,
        });
    }

    /// Stops the loop and joins the thread.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    /// Blocks until the loop ends (for the binary; no stop signal needed).
    pub fn wait(self) {
        if let Some(handle) = self.handle {
            let _ = handle.join();
        }
    }
}

/// Binds the server and runs it on a named thread.
pub fn spawn(cfg: ServerConfig) -> Result<RunningServer, mm_net::NetError> {
    let mut server = Server::new(&cfg)?;
    let addr = server.addr();
    let stats = Arc::new(ServerStats::default());
    let stop = Arc::new(AtomicBool::new(false));
    let (admin_tx, admin_rx) = mpsc_mod::channel();
    let stats_thread = Arc::clone(&stats);
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("mm-server".into())
        .spawn(move || server.run(&stop_thread, &admin_rx, &stats_thread))?;
    Ok(RunningServer {
        addr,
        stats,
        admin: admin_tx,
        stop,
        handle: Some(handle),
    })
}

/// The server: transport, world and the tick loop.
pub struct Server {
    net: ServerNet,
    world: World,
    radius_mm: f32,
    /// The loop start; `ServerTime.sent_at_ms` counts from it.
    start: Instant,
}

impl Server {
    /// Binds the transport; fails when the address is taken.
    pub fn new(cfg: &ServerConfig) -> Result<Self, mm_net::NetError> {
        let net = ServerNet::bind(cfg.bind, cfg.max_clients, mm_net::PROTOCOL_ID)?;
        Ok(Self {
            net,
            world: World::new(),
            radius_mm: cfg.radius_m * 1000.0,
            start: Instant::now(),
        })
    }

    /// The bound address.
    pub fn addr(&self) -> SocketAddr {
        self.net.addr()
    }

    /// The tick loop; returns when `stop` is set.
    fn run(&mut self, stop: &AtomicBool, admin: &Receiver<Admin>, stats: &ServerStats) {
        self.start = Instant::now();
        let mut prev = self.start;
        let mut next = self.start + TICK;
        let mut last_log = self.start;
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let now = Instant::now();
            if now < next {
                std::thread::sleep(next - now);
            }
            let tick_start = Instant::now();
            let dt = tick_start - prev;
            prev = tick_start;
            self.tick_once(dt, admin, stats);
            next += TICK;
            if next < Instant::now() {
                // A tick overran its slot: resync to the next boundary.
                next = Instant::now() + TICK;
            }
            if last_log.elapsed() >= Duration::from_secs(1) {
                let (t, p, v) = (
                    self.world.tick,
                    self.world.players.len(),
                    self.world.vehicles.len(),
                );
                tracing::info!("tick {t}, players {p}, vehicles {v}");
                last_log = Instant::now();
            }
        }
    }

    /// One tick, in the exact order of the module docs.
    fn tick_once(&mut self, dt: Duration, admin: &Receiver<Admin>, stats: &ServerStats) {
        let t0 = Instant::now();

        // Admin commands.
        while let Ok(cmd) = admin.try_recv() {
            match cmd {
                Admin::SetBucket { net_id, bucket } => {
                    self.world.set_bucket(net_id, bucket);
                    if let Some(p) = self.world.players.get(&net_id) {
                        let (client, id, bucket) = (p.client, p.net_id, p.bucket);
                        self.net
                            .send_reliable(client, &Reliable::SetBucket { net_id: id, bucket });
                        // the moved player sees the world state of
                        // the world it lands in (v1: one world).
                        let state: Reliable = self.world.state.into();
                        self.net.send_reliable(client, &state);
                    }
                }
                Admin::SetWorldState {
                    hour,
                    minute,
                    weather,
                } => {
                    self.world.state = mm_protocol::WorldState {
                        hour,
                        minute,
                        weather,
                    };
                }
            }
        }

        // 2. Net update and events.
        match self.net.update(dt) {
            Ok(events) => {
                for ev in events {
                    self.handle_event(ev);
                }
            }
            Err(e) => tracing::warn!(error = %e, "net update failed"),
        }

        // 3. Tick and history.
        self.world.tick = self.world.tick.wrapping_add(1);
        for p in self.world.players.values() {
            if let Some(s) = p.last {
                let pos_m = [
                    s.pos[0] as f32 / 1000.0,
                    s.pos[1] as f32 / 1000.0,
                    s.pos[2] as f32 / 1000.0,
                ];
                self.world
                    .history
                    .record(self.world.tick, p.net_id, pos_m, s.flags.0);
            }
        }

        // 4. One snapshot per client.
        let entries = self
            .world
            .players
            .values()
            .filter_map(|p| p.last.map(|s| (p.net_id, s.pos)));
        let grid = interest::rebuild(entries);
        for p in self.world.players.values() {
            let Some(s) = p.last else { continue };
            let mut snap_players = Vec::new();
            for id in grid.query(s.pos, self.radius_mm, p.net_id) {
                if let Some(q) = self.world.players.get(&id)
                    && q.bucket == p.bucket
                    && let Some(qs) = q.last
                {
                    snap_players.push(qs);
                }
            }
            let mut snap_vehicles = Vec::new();
            for v in self.world.vehicles.values() {
                if v.bucket != p.bucket {
                    continue;
                }
                if let Some(vs) = v.last
                    && interest::dist_mm(vs.pos, s.pos) <= self.radius_mm
                {
                    snap_vehicles.push(vs);
                }
            }
            self.net.send_unreliable(
                p.client,
                &Unreliable::Snapshot {
                    tick: self.world.tick,
                    players: snap_players,
                    vehicles: snap_vehicles,
                },
            );
        }

        // 5. ServerTime heartbeat.
        if self.world.tick.is_multiple_of(SERVERTIME_EVERY) {
            let sent_at_ms = self.start.elapsed().as_millis() as u64;
            for p in self.world.players.values() {
                self.net.send_reliable(
                    p.client,
                    &Reliable::ServerTime {
                        tick: self.world.tick,
                        sent_at_ms,
                    },
                );
            }
        }

        // 5b. World state heartbeat: the server owns the world's
        // time and weather and broadcasts it every second.
        if self.world.tick.is_multiple_of(WORLDSTATE_EVERY) {
            let state: Reliable = self.world.state.into();
            for p in self.world.players.values() {
                self.net.send_reliable(p.client, &state);
            }
        }

        // 6. Flush.
        if let Err(e) = self.net.flush() {
            tracing::warn!(error = %e, "flush failed");
        }

        let us = t0.elapsed().as_micros() as u64;
        stats.ticks.fetch_add(1, Ordering::Relaxed);
        stats.last_tick_us.store(us, Ordering::Relaxed);
        stats.max_tick_us.fetch_max(us, Ordering::Relaxed);
    }

    fn handle_event(&mut self, ev: ServerEvent) {
        match ev {
            // Connected: nothing yet; the player appears with `Hello`.
            ServerEvent::Connected(_) => {}
            ServerEvent::Disconnected(client) => self.on_disconnect(client),
            ServerEvent::Reliable(client, m) => self.on_reliable(client, m),
            ServerEvent::Unreliable(client, m) => self.on_unreliable(client, m),
        }
    }

    fn on_disconnect(&mut self, client: u64) {
        let Some((net_id, bucket)) = self.world.by_client(client).map(|p| (p.net_id, p.bucket))
        else {
            return;
        };
        self.world.players.remove(&net_id);
        self.world.history.remove(net_id);
        for q in self.world.players.values() {
            if q.bucket == bucket {
                self.net
                    .send_reliable(q.client, &Reliable::PlayerLeft { net_id });
            }
        }
        // The ownership rule for vehicles this player owned.
        let owned: Vec<NetId> = self
            .world
            .vehicles
            .values()
            .filter(|v| v.owner == Some(net_id))
            .map(|v| v.net_id)
            .collect();
        for vid in owned {
            let new_owner = vehicles::handover(&mut self.world, vid, None);
            let bucket = self.world.vehicles.get(&vid).map_or(bucket, |v| v.bucket);
            for q in self.world.players.values() {
                if q.bucket == bucket {
                    self.net.send_reliable(
                        q.client,
                        &Reliable::OwnerChanged {
                            vehicle: vid,
                            owner: new_owner,
                        },
                    );
                }
            }
        }
    }

    fn on_reliable(&mut self, client: u64, m: Reliable) {
        match m {
            Reliable::Hello { protocol, name } => {
                if protocol != mp::PROTOCOL_VERSION {
                    tracing::warn!(client, protocol, "protocol mismatch, disconnecting");
                    self.net.disconnect(client);
                    return;
                }
                let net_id = self.world.alloc_net_id();
                self.world.players.insert(
                    net_id,
                    Player {
                        net_id,
                        client,
                        name,
                        bucket: 0,
                        last: None,
                        last_seq: 0,
                        last_ok_pos: [0.0; 3],
                        last_ok_tick: 0,
                        violations: Vec::new(),
                        respawn_pending: false,
                        chat_recent: Vec::new(),
                        chat_drop_logged: false,
                        shot_recent: Vec::new(),
                        shot_drop_logged: false,
                        chat_dropped: 0,
                        shot_dropped: 0,
                        health: MAX_HEALTH,
                    },
                );
                let tick = self.world.tick;
                self.net.send_reliable(
                    client,
                    &Reliable::Welcome {
                        net_id,
                        tick,
                        bucket: 0,
                    },
                );
                // the joiner sees the world state right away.
                let state: Reliable = self.world.state.into();
                self.net.send_reliable(client, &state);
                // Everyone in bucket 0 learns about everyone in bucket 0.
                let joiner_name = self
                    .world
                    .players
                    .get(&net_id)
                    .map_or(String::new(), |p| p.name.clone());
                let joins: Vec<(NetId, String, u32, [i32; 3], u16)> = self
                    .world
                    .players
                    .values()
                    .filter(|q| q.bucket == 0 && q.net_id != net_id)
                    .map(|q| {
                        (
                            q.net_id,
                            q.name.clone(),
                            q.last.map_or(0, |s| s.model),
                            q.last.map_or([0, 0, 0], |s| s.pos),
                            q.last.map_or(0, |s| s.heading),
                        )
                    })
                    .collect();
                for (id, name, model, pos, heading) in &joins {
                    self.net.send_reliable(
                        client,
                        &Reliable::PlayerJoined {
                            net_id: *id,
                            name: name.clone(),
                            model: *model,
                            pos: *pos,
                            heading: *heading,
                        },
                    );
                }
                for q in self
                    .world
                    .players
                    .values()
                    .filter(|q| q.bucket == 0 && q.net_id != net_id)
                {
                    let other = q.client;
                    self.net.send_reliable(
                        other,
                        &Reliable::PlayerJoined {
                            net_id,
                            name: joiner_name.clone(),
                            // The joiner has no state yet; the first
                            // snapshot corrects its ped (rule).
                            model: 0,
                            pos: [0, 0, 0],
                            heading: 0,
                        },
                    );
                }
            }
            Reliable::Chat { text, .. } => {
                let now_tick = self.world.tick;
                let Some(p) = self.world.by_client_mut(client) else {
                    return;
                };
                // at most 5 chats per player per second; the excess
                // drops and logs once per window.
                if !rate_ok(
                    &mut p.chat_recent,
                    &mut p.chat_drop_logged,
                    &mut p.chat_dropped,
                    now_tick,
                    CHAT_MAX_PER_S,
                    "chat",
                ) {
                    return;
                }
                let (from, bucket) = (p.net_id, p.bucket);
                let text = trim256(&text).to_string();
                for q in self.world.players.values() {
                    if q.bucket == bucket {
                        self.net.send_reliable(
                            q.client,
                            &Reliable::Chat {
                                from,
                                text: text.clone(),
                            },
                        );
                    }
                }
            }
            Reliable::SpawnVehicle {
                model,
                pos,
                heading,
                ..
            } => {
                let Some(p) = self.world.by_client(client) else {
                    return;
                };
                let (owner, bucket) = (p.net_id, p.bucket);
                let vid = vehicles::spawn(&mut self.world, owner, bucket);
                for q in self.world.players.values() {
                    if q.bucket == bucket {
                        self.net.send_reliable(
                            q.client,
                            &Reliable::SpawnVehicle {
                                net_id: vid,
                                model,
                                pos,
                                heading,
                                owner,
                            },
                        );
                    }
                }
            }
            Reliable::EnterVehicle { vehicle, seat, .. } => {
                let Some(p) = self.world.by_client(client) else {
                    return;
                };
                let (player_id, bucket) = (p.net_id, p.bucket);
                let changed = vehicles::enter(&mut self.world, player_id, vehicle, seat);
                for q in self.world.players.values() {
                    if q.bucket != bucket {
                        continue;
                    }
                    self.net.send_reliable(
                        q.client,
                        &Reliable::EnterVehicle {
                            player: player_id,
                            vehicle,
                            seat,
                        },
                    );
                    if changed {
                        self.net.send_reliable(
                            q.client,
                            &Reliable::OwnerChanged {
                                vehicle,
                                owner: Some(player_id),
                            },
                        );
                    }
                }
            }
            Reliable::ExitVehicle { vehicle, .. } => {
                let Some(p) = self.world.by_client(client) else {
                    return;
                };
                let (player_id, bucket) = (p.net_id, p.bucket);
                let result = vehicles::exit(&mut self.world, player_id, vehicle);
                for q in self.world.players.values() {
                    if q.bucket != bucket {
                        continue;
                    }
                    self.net.send_reliable(
                        q.client,
                        &Reliable::ExitVehicle {
                            player: player_id,
                            vehicle,
                        },
                    );
                    if result.changed {
                        self.net.send_reliable(
                            q.client,
                            &Reliable::OwnerChanged {
                                vehicle,
                                owner: result.new_owner,
                            },
                        );
                    }
                }
            }
            Reliable::Shot {
                tick_at_view,
                origin,
                dir,
                weapon,
                claimed,
                ..
            } => {
                let now_tick = self.world.tick;
                let Some(p) = self.world.by_client_mut(client) else {
                    return;
                };
                // at most 10 shots per player per second.
                if !rate_ok(
                    &mut p.shot_recent,
                    &mut p.shot_drop_logged,
                    &mut p.shot_dropped,
                    now_tick,
                    SHOT_MAX_PER_S,
                    "shot",
                ) {
                    return;
                }
                let shooter = p.net_id;
                let bucket = p.bucket;
                match claimed {
                    Some((victim, bone)) => {
                        let origin_m = [
                            origin[0] as f32 / 1000.0,
                            origin[1] as f32 / 1000.0,
                            origin[2] as f32 / 1000.0,
                        ];
                        let dir_v = normalize_dir(dir);
                        let hit = lagcomp::accept_hit(
                            &self.world.history,
                            self.world.tick as f64,
                            tick_at_view,
                            victim,
                            origin_m,
                            dir_v,
                            SHOT_MAX_RANGE_M,
                        );
                        if hit {
                            // the damage lands on the victim's
                            // health; at 0 the server sends `Respawn`
                            // (the one teleport validate then allows)
                            // and the health resets for the next life.
                            let dead = self.world.players.get_mut(&victim).is_some_and(|v| {
                                v.health = v.health.saturating_sub(HIT_DAMAGE);
                                v.health == 0
                            });
                            if dead && let Some(v) = self.world.players.get_mut(&victim) {
                                let heading = v.last.map_or(0, |s| s.heading);
                                let (client, ok_pos) = (v.client, v.last_ok_pos);
                                v.health = MAX_HEALTH;
                                v.respawn_pending = true;
                                self.net.send_reliable(
                                    client,
                                    &Reliable::Respawn {
                                        net_id: victim,
                                        pos: [
                                            mp::quant::pos_to_i32(ok_pos[0]),
                                            mp::quant::pos_to_i32(ok_pos[1]),
                                            mp::quant::pos_to_i32(ok_pos[2]),
                                        ],
                                        heading,
                                    },
                                );
                            }
                            // The hit goes to the victim and to the shooter.
                            let targets = if victim == shooter {
                                vec![victim]
                            } else {
                                vec![victim, shooter]
                            };
                            for target in targets {
                                if let Some(q) =
                                    self.world.players.values().find(|q| q.net_id == target)
                                {
                                    let client = q.client;
                                    self.net.send_reliable(
                                        client,
                                        &Reliable::Hit {
                                            attacker: shooter,
                                            victim,
                                            weapon,
                                            bone,
                                            damage: HIT_DAMAGE,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    // Without a claim: relay as an effect to the bucket.
                    None => {
                        for q in self.world.players.values() {
                            if q.bucket == bucket {
                                self.net.send_reliable(
                                    q.client,
                                    &Reliable::Shot {
                                        shooter,
                                        tick_at_view,
                                        origin,
                                        dir,
                                        weapon,
                                        claimed: None,
                                    },
                                );
                            }
                        }
                    }
                }
            }
            // Server-to-client messages never come back.
            _ => {}
        }
    }

    fn on_unreliable(&mut self, client: u64, m: Unreliable) {
        match m {
            Unreliable::Player(s) => {
                let now_tick = self.world.tick;
                let Some(p) = self.world.by_client_mut(client) else {
                    return;
                };
                if s.net_id != p.net_id || s.seq <= p.last_seq {
                    return;
                }
                match validate::player(p, &s, now_tick) {
                    Verdict::Accepted => {
                        p.last = Some(s);
                        p.last_seq = s.seq;
                    }
                    Verdict::Corrected { pos } => {
                        let net_id = p.net_id;
                        let heading = p.last.map_or(0, |l| l.heading);
                        self.net.send_reliable(
                            client,
                            &Reliable::Correction {
                                net_id,
                                pos,
                                heading,
                                hard: false,
                            },
                        );
                    }
                }
            }
            Unreliable::Vehicle(s) => {
                let Some(p) = self.world.by_client(client) else {
                    return;
                };
                let owner = p.net_id;
                let Some(v) = self.world.vehicles.get_mut(&s.net_id) else {
                    return;
                };
                // Only the current owner's states count.
                if v.owner != Some(owner) || s.seq <= v.last_seq {
                    return;
                }
                v.last = Some(s);
                v.last_seq = s.seq;
            }
            // Snapshots are server-to-client.
            Unreliable::Snapshot { .. } => {}
        }
    }
}

/// `Shot.dir` components scaled by [`DIR_SCALE`] become a unit vector.
fn normalize_dir(dir: [i16; 3]) -> [f32; 3] {
    let v = [
        dir[0] as f32 / DIR_SCALE,
        dir[1] as f32 / DIR_SCALE,
        dir[2] as f32 / DIR_SCALE,
    ];
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len < 1e-6 {
        [1.0, 0.0, 0.0]
    } else {
        [v[0] / len, v[1] / len, v[2] / len]
    }
}

/// the per-player rate limit. `recent` holds the ticks of the last
/// accepted events; inside [`RATE_WINDOW_TICKS`] at most `max` pass. The
/// first drop of a window logs (through `logged`); an accepted event
/// clears the flag, so the next window logs again when it drops. Every
/// drop counts (`dropped`), and the log carries the running total.
fn rate_ok(
    recent: &mut Vec<u32>,
    logged: &mut bool,
    dropped: &mut u32,
    now_tick: u32,
    max: u32,
    what: &str,
) -> bool {
    recent.retain(|t| now_tick.saturating_sub(*t) < RATE_WINDOW_TICKS);
    if recent.len() as u32 >= max {
        *dropped += 1;
        if !*logged {
            *logged = true;
            tracing::warn!("rate limit: {what} {max}/s exceeded ({dropped} dropped so far)");
        }
        return false;
    }
    *logged = false;
    recent.push(now_tick);
    true
}

/// Trims a string to at most 256 bytes on a char boundary.
fn trim256(s: &str) -> &str {
    if s.len() <= 256 {
        return s;
    }
    let mut end = 256;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `rate_ok` lets `max` events per 20-tick window pass, counts
    /// every drop, logs once per window (the flag), and admits again once
    /// the window has slid past.
    #[test]
    fn rate_window_slides() {
        let (mut recent, mut logged, mut dropped) = (Vec::new(), false, 0u32);
        let ok = |tick: u32, recent: &mut Vec<u32>, logged: &mut bool, dropped: &mut u32| {
            rate_ok(recent, logged, dropped, tick, 3, "test")
        };
        // Three pass in tick 100, the next two are dropped.
        for _ in 0..3 {
            assert!(ok(100, &mut recent, &mut logged, &mut dropped));
        }
        assert!(!ok(100, &mut recent, &mut logged, &mut dropped));
        assert!(logged, "the first drop of the window logs");
        assert!(!ok(105, &mut recent, &mut logged, &mut dropped));
        assert_eq!(dropped, 2);
        // 19 ticks after the first event the window still holds them.
        assert!(!ok(119, &mut recent, &mut logged, &mut dropped));
        // At 120 they have expired: three more pass, the flag re-arms.
        assert!(ok(120, &mut recent, &mut logged, &mut dropped));
        assert!(!logged, "an accepted event re-arms the log");
        assert!(ok(120, &mut recent, &mut logged, &mut dropped));
        assert!(ok(120, &mut recent, &mut logged, &mut dropped));
        assert!(!ok(120, &mut recent, &mut logged, &mut dropped));
        assert_eq!(dropped, 4);
    }
}

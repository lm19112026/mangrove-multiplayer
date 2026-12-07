//! The per-frame tick: drains `from_net` (never blocks), keeps the
//! [`RemoteTrack`]s of every player up to date, sends the local player's
//! state at 20 Hz and writes the overlay at most once per second.
//! From on it also reads and writes game state.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use mangrove_mp_api::MangroveMpApi;
use mm_net::ClientEvent;
use mm_protocol::quant;
use mm_protocol::{Flags, NetId, PlayerState, Reliable, Unreliable, VehicleState};
use mm_sim::clock::{self, ClockSync};
use mm_sim::interp::{RemoteTrack, Sample};

use crate::net_thread::{In, Out};
use crate::proxies::{NativeBackend, NativesConfig, Proxies};
use crate::vehicles::VehicleProxies;

/// The slowest overlay refresh; the RTT rides along with it.
const OVERLAY_EVERY: Duration = Duration::from_millis(1000);
/// The local player's send rate: at most 20 Hz.
const SEND_EVERY: Duration = Duration::from_millis(50);
/// How far the local player may move between sends before one goes out
/// anyway (a slow frame must not swallow the walk).
const SEND_MOVE_M: f32 = 0.25;
/// A jump this large is a teleport, not a walk: the velocity resets.
const TELEPORT_M: f32 = 25.0;
/// The local player counts as respawned within this distance (m) of the
/// server's respawn point.
const RESPAWN_NEAR_M: f32 = 5.0;

/// What the `Hello` carries; fixed at `mm_init`.
#[derive(Clone, Debug)]
pub struct TickOpts {
    /// The name for `Hello`.
    pub name: String,
    /// The protocol version for `Hello`.
    pub protocol: u16,
}

pub struct Ticker {
    opts: TickOpts,
    /// Our net id, from the `Welcome`.
    net_id: Option<NetId>,
    /// `Hello` sent?
    hello_sent: bool,
    /// No `server=` key: the overlay says why nothing happens.
    pub no_server: bool,
    /// The connect failed; the overlay says so instead of "connecting".
    pub connect_failed: bool,
    /// Remote players (joins minus leaves).
    remote: usize,
    rtt_ms: f64,
    tracks: HashMap<NetId, RemoteTrack>,
    clock: ClockSync,
    t_start: Instant,
    last_overlay_at: Instant,
    /// the local player's send state.
    local: LocalSender,
    /// the remote players' peds.
    proxies: Proxies,
    /// the game writes of the proxies (the RVAs come from the build
    /// TOML; until native discovery finds them every call is skipped and logged).
    backend: NativeBackend,
    /// the session's cars.
    vehicles: VehicleProxies,
    /// the driven car's send state.
    vsend: VehicleSender,
    /// the `DEAD` flag rides the victim's own states (the server
    /// relays them) until the client clears it — the clear comes with
    /// the game-side teleport write (chain).
    dead: bool,
    /// where the server respawns the local player (metres); `dead`
    /// clears when the game reports a position near it.
    respawn_at: Option<[f32; 3]>,
    /// `MM_STATS=1`: the overlay carries the stats lines.
    stats: bool,
    /// The local player's last position read through the chain (the
    /// `MM_STATS` overlay shows it: done-when).
    last_pos: Option<[f32; 3]>,
    /// The newest chat lines and the world state line (the overlay).
    chat: Vec<String>,
    world_line: Option<String>,
    /// The last RTT sample and the EWMA of its changes (the jitter).
    last_rtt_ms: f64,
    rtt_jitter_ms: f64,
    /// The last loss/throughput report of the net thread.
    net_info: mm_net::NetInfo,
}

/// The driven car's send state: 20 Hz, like the player's.
struct VehicleSender {
    seq: u32,
    next_send: Instant,
}

impl VehicleSender {
    fn new() -> Self {
        Self {
            seq: 0,
            next_send: Instant::now(),
        }
    }
}

/// The local player's send state.
struct LocalSender {
    /// The last state sent; `None` until the first read of the game.
    last: Option<PlayerState>,
    next_send: Instant,
    seq: u32,
    /// When the position last read differed by more than
    /// [`TELEPORT_M`]: the velocity resets to zero.
    jumped: bool,
}

impl LocalSender {
    fn new() -> Self {
        Self {
            last: None,
            next_send: Instant::now(),
            seq: 0,
            jumped: false,
        }
    }
}

impl Ticker {
    pub fn new(name: String, protocol: u16) -> Self {
        Self::with_natives(name, protocol, NativesConfig::from_env())
    }

    /// `new` with an explicit natives config (the tests pass the zero
    /// config so no game call can happen).
    pub(crate) fn with_natives(name: String, protocol: u16, natives: NativesConfig) -> Self {
        Self {
            opts: TickOpts { name, protocol },
            net_id: None,
            hello_sent: false,
            no_server: false,
            connect_failed: false,
            remote: 0,
            rtt_ms: 0.0,
            tracks: HashMap::new(),
            clock: ClockSync::new(),
            t_start: Instant::now(),
            // Write the overlay on the first tick.
            last_overlay_at: Instant::now() - OVERLAY_EVERY,
            local: LocalSender::new(),
            proxies: Proxies::new(),
            backend: NativeBackend::new(natives, None),
            vehicles: VehicleProxies::new(),
            vsend: VehicleSender::new(),
            dead: false,
            respawn_at: None,
            stats: std::env::var("MM_STATS").as_deref() == Ok("1"),
            last_pos: None,
            chat: Vec::new(),
            world_line: None,
            last_rtt_ms: 0.0,
            rtt_jitter_ms: 0.0,
            net_info: mm_net::NetInfo::default(),
        }
    }

    /// A frame without a net thread (no server, or the connect failed):
    /// the overlay still explains.
    pub fn tick_idle(&mut self, api: &MangroveMpApi) {
        self.overlay(api);
    }

    /// One frame: drains the channel, updates the tracks, sends the local
    /// player at 20 Hz, refreshes the overlay. Never blocks on the
    /// channels.
    pub fn tick(
        &mut self,
        _world_frame: u64,
        from_net: &Receiver<In>,
        to_net: &Sender<Out>,
        api: &MangroveMpApi,
    ) {
        let local_ms = self.t_start.elapsed().as_secs_f64() * 1000.0;
        while let Ok(msg) = from_net.try_recv() {
            match msg {
                In::Rtt(ms) => {
                    if self.last_rtt_ms > 0.0 && ms > 0.0 {
                        self.rtt_jitter_ms =
                            0.9 * self.rtt_jitter_ms + 0.1 * (ms - self.last_rtt_ms).abs();
                    }
                    self.last_rtt_ms = ms;
                    self.rtt_ms = ms;
                }
                In::Net(info) => self.net_info = info,
                In::Diag(text) => crate::log_text(api, &text),
                In::Event(ev) => self.event(ev, to_net, api, local_ms),
            }
        }
        self.send_local(api, to_net);
        // the driven car's state (nothing until the chain's vehicle
        // address exists — placeholder pattern).
        self.send_vehicle(api, to_net);
        // drive every remote ped from its track (the snap rule and
        // the heading/blend writes live in `Proxies::apply`).
        self.backend.set_api(*api);
        let now_ms = self.clock.server_tick_now(local_ms) * clock::TICK_MS;
        self.proxies
            .drive(&mut self.backend, &mut self.tracks, now_ms);
        self.overlay(api);
    }

    /// reads the local player's position through the API table and
    /// sends it at 20 Hz. The game-side addresses arrive with chain;
    /// until then the position is zero and the send is skipped (a zero
    /// position would read as a teleport every frame).
    fn send_local(&mut self, api: &MangroveMpApi, to_net: &Sender<Out>) {
        let Some(net_id) = self.net_id else {
            return;
        };
        // The chain's position address is not known yet; with no
        // address there is nothing to read and nothing to send.
        let Some(pos) = local_position(api) else {
            return;
        };
        self.last_pos = Some(pos);
        if self.dead
            && self.respawn_at.is_some_and(|r| {
                let d = [pos[0] - r[0], pos[1] - r[1]];
                (d[0] * d[0] + d[1] * d[1]).sqrt() <= RESPAWN_NEAR_M
            })
        {
            // the game reports a position at the respawn point —
            // the teleport has landed; DEAD stops riding the states.
            self.dead = false;
            self.respawn_at = None;
        }
        let now = Instant::now();
        let moved = self
            .local
            .last
            .map(|l| {
                let d = [
                    pos[0] - quant::pos_from_i32(l.pos[0]),
                    pos[1] - quant::pos_from_i32(l.pos[1]),
                ];
                (d[0] * d[0] + d[1] * d[1]).sqrt()
            })
            .unwrap_or(0.0);
        if moved > TELEPORT_M {
            self.local.jumped = true;
        }
        let due = now >= self.local.next_send;
        if !due && moved < SEND_MOVE_M {
            return;
        }
        self.local.seq = self.local.seq.wrapping_add(1);
        let vel = match (&self.local.last, self.local.jumped) {
            (Some(last), false) => {
                let dt = SEND_EVERY.as_secs_f32();
                [
                    quant::vel_to_i16((pos[0] - quant::pos_from_i32(last.pos[0])) / dt),
                    quant::vel_to_i16((pos[1] - quant::pos_from_i32(last.pos[1])) / dt),
                    quant::vel_to_i16((pos[2] - quant::pos_from_i32(last.pos[2])) / dt),
                ]
            }
            // First sample or after a teleport: no velocity guess.
            _ => [0, 0, 0],
        };
        let state = PlayerState {
            net_id,
            seq: self.local.seq,
            // The server tick estimate; the server re-times it anyway.
            tick: self
                .clock
                .server_tick_now(self.t_start.elapsed().as_secs_f64() * 1000.0)
                as u32,
            pos: [
                quant::pos_to_i32(pos[0]),
                quant::pos_to_i32(pos[1]),
                quant::pos_to_i32(pos[2]),
            ],
            heading: 0,
            vel,
            blend: 0,
            // DEAD rides the victim's own states until the
            // client clears it (above).
            flags: if self.dead {
                Flags(Flags::DEAD)
            } else {
                Flags(0)
            },
            model: 0,
            weapon: 0,
            vehicle: None,
        };
        let _ = to_net.try_send(Out::Unreliable(Unreliable::Player(state)));
        self.local.last = Some(state);
        self.local.jumped = false;
        self.local.next_send = now + SEND_EVERY;
        if now - self.local.next_send > Duration::from_millis(200) {
            // Stalled (frame starvation): resync to now.
            self.local.next_send = now + SEND_EVERY;
        }
    }

    /// reads the driven car's position through the chain's vehicle
    /// address and sends `Unreliable::Vehicle` at 20 Hz. The address
    /// arrives from a scan; until then (or while the player owns no car)
    /// nothing is sent — the same placeholder pattern as [`send_local`].
    fn send_vehicle(&mut self, api: &MangroveMpApi, to_net: &Sender<Out>) {
        let Some(net_id) = self.net_id else {
            return;
        };
        let Some(car) = self.vehicles.owned_by(net_id) else {
            return;
        };
        let Some(addr) = crate::chain::vehicle_pos_addr() else {
            return;
        };
        let mut buf = [0u8; 12];
        if !(api.read)(addr, buf.as_mut_ptr(), 12) {
            return;
        }
        let now = Instant::now();
        if now < self.vsend.next_send {
            return;
        }
        let pos: [f32; 3] = std::array::from_fn(|i| {
            f32::from_ne_bytes([buf[i * 4], buf[i * 4 + 1], buf[i * 4 + 2], buf[i * 4 + 3]])
        });
        self.vsend.seq = self.vsend.seq.wrapping_add(1);
        let state = VehicleState {
            net_id: car,
            seq: self.vsend.seq,
            // The server tick estimate; the server re-times it anyway.
            tick: self
                .clock
                .server_tick_now(self.t_start.elapsed().as_secs_f64() * 1000.0)
                as u32,
            // Model, rotation, velocity and the input fields arrive with
            // vehicle pool; zeros until then.
            model: 0,
            pos: [
                quant::pos_to_i32(pos[0]),
                quant::pos_to_i32(pos[1]),
                quant::pos_to_i32(pos[2]),
            ],
            rot: [0; 4],
            vel: [0; 3],
            throttle: 0,
            brake: 0,
            steer: 0,
            handbrake: false,
            doors: 0,
            damage: 0,
        };
        let _ = to_net.try_send(Out::Unreliable(Unreliable::Vehicle(state)));
        self.vsend.next_send = now + SEND_EVERY;
    }

    fn event(&mut self, ev: ClientEvent, to_net: &Sender<Out>, api: &MangroveMpApi, local_ms: f64) {
        match ev {
            ClientEvent::Connected if !self.hello_sent => {
                crate::log_text(api, "transport connected; sending Hello");
                self.hello_sent = true;
                let _ = to_net.try_send(Out::Reliable(Reliable::Hello {
                    protocol: self.opts.protocol,
                    name: self.opts.name.clone(),
                }));
            }
            ClientEvent::Connected => {}
            ClientEvent::Disconnected => {
                crate::log_text(api, &format!("disconnected (rtt {:.0} ms)", self.rtt_ms));
            }
            ClientEvent::Reliable(Reliable::Welcome { net_id, .. }) => {
                self.net_id = Some(net_id);
            }
            ClientEvent::Reliable(Reliable::PlayerJoined {
                net_id,
                model,
                pos,
                heading,
                ..
            }) => {
                self.remote += 1;
                // the ped spawns at the announced position (the
                // joiner itself announces the origin; its first snapshot
                // corrects it, by the snap rule).
                let pos_m = [
                    quant::pos_from_i32(pos[0]),
                    quant::pos_from_i32(pos[1]),
                    quant::pos_from_i32(pos[2]),
                ];
                let heading_rad = quant::heading_from_u16(heading);
                self.proxies
                    .on_join(&mut self.backend, net_id, model, pos_m, heading_rad);
            }
            ClientEvent::Reliable(Reliable::PlayerLeft { net_id }) => {
                self.remote = self.remote.saturating_sub(1);
                self.tracks.remove(&net_id);
                self.proxies.on_leave(&mut self.backend, net_id);
            }
            // the car events (the server owns the rules; the client
            // mirrors them — ).
            ClientEvent::Reliable(Reliable::SpawnVehicle {
                net_id,
                model,
                pos,
                heading,
                owner,
            }) => {
                self.vehicles
                    .on_spawn(&mut self.backend, net_id, model, pos, heading, owner);
            }
            ClientEvent::Reliable(Reliable::EnterVehicle {
                player,
                vehicle,
                seat,
            }) => {
                self.vehicles.on_enter(player, vehicle, seat);
            }
            ClientEvent::Reliable(Reliable::ExitVehicle { player, vehicle }) => {
                self.vehicles.on_exit(player, vehicle);
            }
            ClientEvent::Reliable(Reliable::OwnerChanged { vehicle, owner }) => {
                self.vehicles.on_owner(vehicle, owner);
            }
            ClientEvent::Reliable(Reliable::ServerTime { tick, .. }) => {
                self.clock.on_server_time(tick, self.rtt_ms, local_ms);
            }
            ClientEvent::Reliable(Reliable::WorldState {
                hour,
                minute,
                weather,
            }) => {
                // the overlay and the log carry the world state; the
                // MM write into the game comes with its RVA (the runs).
                let line = format!("world {hour:02}:{minute:02} weather {weather}");
                if self.world_line.as_deref() != Some(line.as_str()) {
                    crate::log_text(api, &line);
                    self.world_line = Some(line);
                }
            }
            ClientEvent::Reliable(Reliable::Chat { from, text }) => {
                // the chat shows in the overlay (the newest lines);
                // it appears on the next frame, not on the 1 s refresh.
                self.chat.push(format!("chat {from}: {text}"));
                if self.chat.len() > crate::stats::CHAT_LINES {
                    self.chat.remove(0);
                }
                self.last_overlay_at = Instant::now() - OVERLAY_EVERY;
            }
            ClientEvent::Reliable(Reliable::Respawn { net_id, pos, .. }) => {
                // the server sent the respawn point; the local
                // player's teleport rides the game (the chain's address
                // arrives from a scan). The log names the culprit until then.
                crate::log_text(api, &format!("respawn for net id {net_id}"));
                if self.net_id == Some(net_id) {
                    // The victim's own states carry DEAD from here until
                    // the game reports the respawn point (send_local).
                    self.dead = true;
                    self.respawn_at = Some([
                        quant::pos_from_i32(pos[0]),
                        quant::pos_from_i32(pos[1]),
                        quant::pos_from_i32(pos[2]),
                    ]);
                }
            }
            ClientEvent::Unreliable(Unreliable::Snapshot {
                tick,
                players,
                vehicles,
            }) => {
                let arrival_ms = self.clock.server_tick_now(local_ms) * clock::TICK_MS;
                for s in players {
                    let track = self.tracks.entry(s.net_id).or_default();
                    track.push(
                        Sample {
                            t_ms: tick as f64 * clock::TICK_MS,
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
                        },
                        arrival_ms,
                    );
                }
                // every car in the snapshot corrects toward the
                // server state.
                self.vehicles.apply_all(&mut self.backend, &vehicles);
            }
            _ => {}
        }
    }

    fn overlay(&mut self, api: &MangroveMpApi) {
        if self.last_overlay_at.elapsed() < OVERLAY_EVERY {
            return;
        }
        self.last_overlay_at = Instant::now();
        let status = match self.net_id {
            Some(_) => format!(
                "MM connected, rtt {:.0} ms, players {}, proxies {}, cars {}",
                self.rtt_ms,
                self.remote + 1,
                self.proxies.len(),
                self.vehicles.len()
            ),
            None if self.no_server => "MM: no server (pass server=host:port)".to_string(),
            None if self.connect_failed => "MM: connect failed".to_string(),
            None if self.hello_sent => "MM connecting...".to_string(),
            None => "MM starting...".to_string(),
        };
        let stats = if self.stats && self.net_id.is_some() {
            crate::stats::lines(&self.stats_view())
        } else {
            Vec::new()
        };
        let text = crate::stats::compose(&status, self.world_line.as_deref(), &self.chat, &stats);
        (api.overlay_text)(text.as_ptr(), text.len());
    }

    /// The numbers behind the `MM_STATS` lines.
    pub(crate) fn stats_view(&self) -> crate::stats::StatsView {
        let proxies = self
            .tracks
            .iter()
            .filter_map(|(id, track)| {
                let newest = track.newest()?;
                let shown = track.last_shown()?.pos;
                let d = [
                    shown[0] - newest.pos[0],
                    shown[1] - newest.pos[1],
                    shown[2] - newest.pos[2],
                ];
                Some(crate::stats::ProxyView {
                    net_id: *id,
                    behind_m: (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt(),
                    delay_ms: track.delay_ms(),
                    jitter_ms: track.jitter_ms(),
                })
            })
            .collect();
        crate::stats::StatsView {
            rtt_ms: self.rtt_ms,
            rtt_jitter_ms: self.rtt_jitter_ms,
            loss: self.net_info.loss,
            recv_bps: self.net_info.recv_bps,
            sent_bps: self.net_info.sent_bps,
            clock_offset_ms: self.clock.offset_ms(),
            snaps: self.proxies.snaps(),
            pos: self.last_pos,
            proxies,
        }
    }
}

/// The local player's position, read through the API table. The chain's
/// position address arrives from a scan; until then this is `None`.
pub(crate) fn local_position(api: &MangroveMpApi) -> Option<[f32; 3]> {
    let addr = crate::chain::resolve_position(api)?;
    let mut buf = [0u8; 12];
    let ok = (api.read)(addr, buf.as_mut_ptr(), 12);
    if !ok {
        return None;
    }
    Some(std::array::from_fn(|i| {
        f32::from_ne_bytes([buf[i * 4], buf[i * 4 + 1], buf[i * 4 + 2], buf[i * 4 + 3]])
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::vehicles::CarBackend;
    use mangrove_mp_api::{API_VERSION, MmHookFn, MpPad};
    use mm_sim::interp::Shown;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    // -- a fake api table (the exports test has the same shape) --

    extern "C" fn image_base() -> u64 {
        0x1400_0000
    }

    /// What the fake `read` returns: the x coordinate, as f32 bits; while
    /// `MOVING` is set, x walks at 1.5 m/s from the first read instead.
    static READ_X: AtomicU32 = AtomicU32::new(0x3fc0_0000); // 1.5
    static MOVING: AtomicBool = AtomicBool::new(false);
    static WALK_START: OnceLock<Instant> = OnceLock::new();

    extern "C" fn read(_addr: u64, out: *mut u8, len: usize) -> bool {
        let x = if MOVING.load(Ordering::Relaxed) {
            WALK_START.get_or_init(Instant::now).elapsed().as_secs_f32() * 1.5
        } else {
            f32::from_bits(READ_X.load(Ordering::Relaxed))
        };
        let pos: [f32; 3] = [x, 2.5, 0.0];
        // SAFETY: the caller hands out `len` writable bytes at `out`.
        let bytes = unsafe { std::slice::from_raw_parts_mut(out, len) };
        for (i, v) in pos.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&v.to_ne_bytes());
        }
        true
    }

    extern "C" fn write(_addr: u64, _data: *const u8, _len: usize) -> bool {
        true
    }

    extern "C" fn world_frame() -> u64 {
        1
    }

    extern "C" fn set_pad(_pad: *const MpPad, _active: bool) {}

    /// The last text the fake `overlay_text` received.
    static OVERLAY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

    extern "C" fn overlay_text(text: *const u8, len: usize) {
        // SAFETY: the caller passes `len` readable bytes at `text`.
        let bytes = unsafe { std::slice::from_raw_parts(text, len) };
        if let Ok(mut last) = OVERLAY.lock() {
            *last = String::from_utf8_lossy(bytes).into_owned();
        }
    }

    extern "C" fn log(_text: *const u8, _len: usize) {}

    unsafe extern "C" fn detour(
        _rva: u32,
        _expected: *const u8,
        _expected_len: usize,
        _hook: MmHookFn,
    ) -> u64 {
        0
    }

    fn api_table() -> MangroveMpApi {
        MangroveMpApi {
            version: API_VERSION,
            size: std::mem::size_of::<MangroveMpApi>() as u32,
            image_base,
            read,
            write,
            world_frame,
            set_pad,
            overlay_text,
            log,
            detour,
        }
    }

    /// A backend that spawns one car with handle 1.
    #[derive(Default)]
    struct OneCar;

    impl CarBackend for OneCar {
        fn spawn_car(&mut self, _model: u32, _pos: [f32; 3], _heading: f32) -> Option<u64> {
            Some(1)
        }
        fn set_car_transform(&mut self, _car: u64, _pos: [f32; 3]) {}
    }

    /// `send_vehicle` sends nothing while the chain's vehicle
    /// address is `None` (placeholder), sends the owned car's
    /// state once the address exists, and sends nothing for a player
    /// who owns no car.
    #[test]
    fn send_vehicle_waits_for_the_chain() {
        let _guard = crate::chain::LOCK.lock().unwrap();
        let mut ticker = Ticker::new("t".into(), 1);
        ticker.net_id = Some(7);
        ticker.vehicles.on_spawn(&mut OneCar, 7, 0, [0, 0, 0], 0, 7);
        let (tx, rx) = crossbeam_channel::unbounded();
        let api = api_table();

        crate::chain::clear();
        ticker.send_vehicle(&api, &tx);
        assert!(rx.try_recv().is_err(), "sent with no chain address");

        crate::chain::set_vehicle_pos_addr(0x1600_0000);
        ticker.send_vehicle(&api, &tx);
        match rx.try_recv() {
            Ok(Out::Unreliable(Unreliable::Vehicle(s))) => {
                assert_eq!(s.net_id, 7);
                // The fake read yields (1.5, 2.5, 0.0) m.
                assert_eq!(s.pos, [1500, 2500, 0]);
            }
            other => panic!("expected a Vehicle, got {other:?}"),
        }

        // A player who owns no car sends nothing, address or not.
        let mut nobody = Ticker::new("t".into(), 1);
        nobody.net_id = Some(8);
        let (tx2, rx2) = crossbeam_channel::unbounded();
        nobody.send_vehicle(&api, &tx2);
        assert!(rx2.try_recv().is_err());
        crate::chain::clear();
    }

    /// after `Respawn` for the local player the states carry DEAD
    /// until the game reports a position near the respawn point.
    #[test]
    fn dead_flag_rides_until_the_respawn_point_is_reached() {
        let _guard = crate::chain::LOCK.lock().unwrap();
        MOVING.store(false, Ordering::Relaxed);
        READ_X.store(100.0f32.to_bits(), Ordering::Relaxed);
        crate::chain::set_position_addr(0x1500_0000);
        let mut ticker = Ticker::with_natives("t".into(), 1, NativesConfig::default());
        ticker.net_id = Some(5);
        let (tx, rx) = crossbeam_channel::unbounded();
        let api = api_table();
        // Respawn for somebody else: nothing changes.
        ticker.event(
            ClientEvent::Reliable(Reliable::Respawn {
                net_id: 6,
                pos: [0, 0, 0],
                heading: 0,
            }),
            &tx,
            &api,
            0.0,
        );
        assert!(!ticker.dead);
        // Respawn for us at (10 m, 2.5 m): the player is still at x = 100.
        ticker.event(
            ClientEvent::Reliable(Reliable::Respawn {
                net_id: 5,
                pos: [10_000, 2_500, 0],
                heading: 0,
            }),
            &tx,
            &api,
            0.0,
        );
        assert!(ticker.dead);
        let flags_of = |rx: &crossbeam_channel::Receiver<Out>| match rx.try_recv() {
            Ok(Out::Unreliable(Unreliable::Player(s))) => s.flags,
            other => panic!("expected a Player state, got {other:?}"),
        };
        ticker.send_local(&api, &tx);
        assert!(flags_of(&rx).has(Flags::DEAD), "DEAD must ride the state");
        // The game moves the player to the respawn point: DEAD clears.
        READ_X.store(11.0f32.to_bits(), Ordering::Relaxed);
        ticker.local.next_send = Instant::now();
        ticker.send_local(&api, &tx);
        assert!(!flags_of(&rx).has(Flags::DEAD), "DEAD must clear");
        assert!(!ticker.dead);
        READ_X.store(1.5f32.to_bits(), Ordering::Relaxed);
        crate::chain::clear();
    }

    /// at the tick level: two sessions against one server, one
    /// through a bad link (100 ms / 20 ms / 2 %), both walking. B learns
    /// A (join + a moving track) and measures an RTT of at least the
    /// link's round trip; A learns B too.
    #[test]
    fn two_sessions_over_a_bad_link() {
        use mm_net::sim::LinkProfile;
        let _guard = crate::chain::LOCK.lock().unwrap();
        MOVING.store(true, Ordering::Relaxed);
        crate::chain::set_position_addr(0x1500_0000);
        let srv = mm_server::spawn(mm_server::ServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            max_clients: 8,
            radius_m: 400.0,
        })
        .unwrap();
        let api = api_table();
        let ha = crate::net_thread::NetHandle::start(srv.addr, 11, None).unwrap();
        let hb = crate::net_thread::NetHandle::start(
            srv.addr,
            12,
            Some(LinkProfile {
                latency_ms: 100,
                jitter_ms: 20,
                loss: 0.02,
            }),
        )
        .unwrap();
        let mut a = Ticker::with_natives("a".into(), 1, NativesConfig::default());
        let mut b = Ticker::with_natives("b".into(), 1, NativesConfig::default());
        let start = Instant::now();
        // B's shown position of A at 3 s and at 7 s into the run.
        let mut shown_x: [Option<f32>; 2] = [None, None];
        while start.elapsed() < Duration::from_secs(8) {
            a.tick(1, &ha.from_net, &ha.to_net, &api);
            b.tick(1, &hb.from_net, &hb.to_net, &api);
            for (i, at) in [3.0, 7.0].into_iter().enumerate() {
                if shown_x[i].is_none()
                    && start.elapsed().as_secs_f64() >= at
                    && let Some(id) = a.net_id
                    && let Some(track) = b.tracks.get_mut(&id)
                {
                    let now_ms = b
                        .clock
                        .server_tick_now(b.t_start.elapsed().as_secs_f64() * 1000.0)
                        * clock::TICK_MS;
                    if let Shown::Interpolated(s) | Shown::Extrapolated(s) | Shown::Held(s) =
                        track.sample_at(now_ms)
                    {
                        shown_x[i] = Some(s.pos[0]);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        ha.stop();
        hb.stop();
        srv.stop();
        MOVING.store(false, Ordering::Relaxed);
        crate::chain::clear();

        assert!(a.net_id.is_some() && b.net_id.is_some());
        assert_eq!(a.remote, 1, "A never learned B");
        assert_eq!(b.remote, 1, "B never learned A");
        // A walks 1.5 m/s: 4 s apart the shown x differs by about 6 m
        // (the delay buffer shifts both samples alike).
        let (x3, x7) = (
            shown_x[0].expect("no shown A at 3 s"),
            shown_x[1].expect("no shown A at 7 s"),
        );
        assert!(
            (x7 - x3 - 6.0).abs() < 1.5,
            "A walked {x3} -> {x7} m in B's view"
        );
        assert!(
            b.rtt_ms >= 150.0 && b.rtt_ms < 500.0,
            "B's RTT {} ms",
            b.rtt_ms
        );
    }

    /// chat and the world state reach the overlay text; only the
    /// newest three chat lines stay; the text never exceeds the HUD's
    /// eight lines.
    #[test]
    fn chat_and_world_state_reach_the_overlay() {
        let mut ticker = Ticker::with_natives("t".into(), 1, NativesConfig::default());
        ticker.net_id = Some(1);
        let (tx, _rx) = crossbeam_channel::unbounded();
        let api = api_table();
        ticker.event(
            ClientEvent::Reliable(Reliable::WorldState {
                hour: 13,
                minute: 5,
                weather: 2,
            }),
            &tx,
            &api,
            0.0,
        );
        for i in 0..5 {
            ticker.event(
                ClientEvent::Reliable(Reliable::Chat {
                    from: 9,
                    text: format!("hello {i}"),
                }),
                &tx,
                &api,
                0.0,
            );
        }
        // A chat arrival forces the next overlay call through the 1 s gate.
        ticker.overlay(&api);
        let text = OVERLAY.lock().unwrap().clone();
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("MM connected"), "{text}");
        assert_eq!(lines[1], "world 13:05 weather 2");
        assert_eq!(
            &lines[2..],
            &["chat 9: hello 2", "chat 9: hello 3", "chat 9: hello 4"]
        );
        assert!(lines.len() <= crate::stats::MAX_LINES);
    }
}

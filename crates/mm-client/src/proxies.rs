//! The proxies: remote players as peds in the game.
//!
//! Every remote player gets one ped. [`Proxies`] spawns it on
//! `PlayerJoined`, drives it every world frame from the player's
//! [`RemoteTrack`] (position correction, heading, move-blend — the snap
//! rule: the position write carries `snap` only above 5 m) and deletes it
//! on `PlayerLeft`. The game writes go through the [`PedBackend`] trait:
//! [`NativeBackend`] calls the natives with the RVAs of the build TOML
//! ([`NativesConfig`]); until native discovery finds them (or the TOML is
//! missing) every RVA is 0 and the backend logs once per native and
//! skips the call — the bookkeeping and the tests run either way.
//!
//! The "scripted entity" flag is set on every spawn when
//! [`NativesConfig::set_scripted`] is known; the flag itself is found by
//! comparing a cutscene ped with an ambient ped (like ), not here.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use mm_protocol::NetId;
use mm_sim::interp::{RemoteTrack, Shown};

/// The snap rule: a position write above this distance is a
/// snap, at or below it a correction toward the shown position.
pub const SNAP_M: f32 = 5.0;

/// The RVAs the proxies need (native discovery finds them; the build TOML's
/// `[natives]` section carries them). 0 = not found: the backend logs once
/// per native and skips the call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativesConfig {
    /// `create_ped(model, x, y, z, heading) -> handle`.
    pub create_ped: u64,
    /// `set_coords(entity, x, y, z, snap)`.
    pub set_coords: u64,
    /// `set_heading(entity, heading)`.
    pub set_heading: u64,
    /// `set_blend(entity, move_blend)`.
    pub set_blend: u64,
    /// `delete_entity(entity)`.
    pub delete_entity: u64,
    /// `set_scripted(entity)` — the flag.
    pub set_scripted: u64,
    /// The offset of the scripted-entity flag inside the ped struct
    ///.
    pub scripted_flag_offset: u32,
    /// `create_vehicle(model, x, y, z, heading) -> handle`.
    pub create_vehicle: u64,
    /// `set_vehicle_transform(entity, x, y, z)`.
    pub set_vehicle_transform: u64,
}

impl NativesConfig {
    /// Parses the `[natives]` section of a build TOML by hand: one
    /// `key = 0x…` (or decimal) line per key, `#` comments, unknown keys
    /// ignored. A missing or broken file gives the zero config.
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    /// The config from the environment (paths via env):
    /// `MM_GAME_TOML` when set, else the single `*.toml` of
    /// `<cache>/builds/` (the cache directory of the scan). No file
    /// anywhere = the zero config.
    pub fn from_env() -> Self {
        match toml_path_from_env() {
            Some(p) => Self::load(&p),
            None => Self::default(),
        }
    }

    fn parse(text: &str) -> Self {
        let mut cfg = Self::default();
        let mut in_natives = false;
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                in_natives = section.trim() == "natives";
                continue;
            }
            if !in_natives {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_end_matches(',').trim();
            let parsed = if let Some(hex) = value
                .strip_prefix("0x")
                .or_else(|| value.strip_prefix("0X"))
            {
                u64::from_str_radix(hex, 16).ok()
            } else {
                value.parse::<u64>().ok()
            };
            let Some(parsed) = parsed else { continue };
            match key.trim() {
                "create_ped" => cfg.create_ped = parsed,
                "set_coords" => cfg.set_coords = parsed,
                "set_heading" => cfg.set_heading = parsed,
                "set_blend" => cfg.set_blend = parsed,
                "delete_entity" => cfg.delete_entity = parsed,
                "set_scripted" => cfg.set_scripted = parsed,
                "scripted_flag_offset" => {
                    cfg.scripted_flag_offset = u32::try_from(parsed).unwrap_or_default();
                }
                "create_vehicle" => cfg.create_vehicle = parsed,
                "set_vehicle_transform" => cfg.set_vehicle_transform = parsed,
                _ => {}
            }
        }
        cfg
    }
}

/// The build TOML's path: `MM_GAME_TOML`, else the single `*.toml` of
/// `<cache>/builds/`.
pub(crate) fn toml_path_from_env() -> Option<PathBuf> {
    std::env::var_os("MM_GAME_TOML")
        .map(PathBuf::from)
        .or_else(default_builds_toml)
}

/// The single `*.toml` of `<cache>/builds/`, when there is exactly one.
fn default_builds_toml() -> Option<PathBuf> {
    let dir = mm_game::scan::cache_dir().join("builds");
    let entries = std::fs::read_dir(&dir).ok()?;
    let mut found = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "toml") {
            if found.is_some() {
                // Ambiguous: two builds side by side; the env decides.
                return None;
            }
            found = Some(path);
        }
    }
    found
}

/// The game writes one proxy needs. Two implementations: the real
/// [`NativeBackend`] and the tests' recording one.
pub trait PedBackend {
    /// Spawns a ped; `None` when the native is missing or the call failed.
    fn spawn(&mut self, model: u32, pos: [f32; 3], heading: f32) -> Option<u64>;
    /// Writes the position; `snap` marks the > [`SNAP_M`] jump.
    fn set_coords(&mut self, ped: u64, pos: [f32; 3], snap: bool);
    /// Writes the heading (radians).
    fn set_heading(&mut self, ped: u64, heading: f32);
    /// Writes the move-blend ratio (0..1).
    fn set_blend(&mut self, ped: u64, blend: f32);
    /// Sets the scripted-entity flag.
    fn set_scripted(&mut self, ped: u64);
    /// Deletes the ped.
    fn delete(&mut self, ped: u64);
}

/// The real backend: every write goes through
/// [`crate::natives::call_native`] with the config's RVA. A 0 RVA logs
/// once per native (through the API table's `log`) and skips the call.
pub struct NativeBackend {
    pub(crate) cfg: NativesConfig,
    api: Option<mangrove_mp_api::MangroveMpApi>,
    /// The natives already logged as missing (once each).
    pub(crate) logged: HashSet<&'static str>,
}

impl NativeBackend {
    pub fn new(cfg: NativesConfig, api: Option<mangrove_mp_api::MangroveMpApi>) -> Self {
        Self {
            cfg,
            api,
            logged: HashSet::new(),
        }
    }

    /// The API table for the missing-native log; the tick sets it every
    /// frame (the log needs the table's `log` callback).
    pub fn set_api(&mut self, api: mangrove_mp_api::MangroveMpApi) {
        self.api = Some(api);
    }

    /// The config's RVA for `rva`, logging once when it is 0.
    pub(crate) fn rva(&mut self, name: &'static str, rva: u64) -> Option<u64> {
        if rva != 0 {
            return Some(rva);
        }
        if self.logged.insert(name) {
            self.log(&format!(
                "proxies: {name} has no RVA (native discovery finds it); the call is skipped"
            ));
        }
        None
    }

    fn log(&self, text: &str) {
        if let Some(api) = self.api {
            crate::log_text(&api, text);
        }
    }

    /// Calls the native at `rva` (relative to the image base, which the
    /// API table reports) with `slots[..argc]`; `None` on panic or when
    /// no API table has been set yet.
    pub(crate) fn call(&self, rva: u64, argc: u32, slots: &[u64; 32]) -> Option<u64> {
        let api = self.api?;
        let addr = crate::natives::native_addr((api.image_base)(), rva);
        // SAFETY: the RVA is a native's offset per the config; the slots
        // outlive the call (they live in this frame).
        unsafe { crate::natives::call_native(addr, argc, slots) }
    }
}

impl PedBackend for NativeBackend {
    fn spawn(&mut self, model: u32, pos: [f32; 3], heading: f32) -> Option<u64> {
        let rva = self.rva("create_ped", self.cfg.create_ped)?;
        let mut slots = [0u64; 32];
        slots[0] = u64::from(model);
        for (slot, value) in slots[1..4].iter_mut().zip(pos) {
            *slot = f32::to_bits(value) as u64;
        }
        slots[4] = f32::to_bits(heading) as u64;
        self.call(rva, 5, &slots)
    }

    fn set_coords(&mut self, ped: u64, pos: [f32; 3], snap: bool) {
        let Some(rva) = self.rva("set_coords", self.cfg.set_coords) else {
            return;
        };
        let mut slots = [0u64; 32];
        slots[0] = ped;
        for (slot, value) in slots[1..4].iter_mut().zip(pos) {
            *slot = f32::to_bits(value) as u64;
        }
        slots[4] = u64::from(snap);
        let _ = self.call(rva, 5, &slots);
    }

    fn set_heading(&mut self, ped: u64, heading: f32) {
        let Some(rva) = self.rva("set_heading", self.cfg.set_heading) else {
            return;
        };
        let mut slots = [0u64; 32];
        slots[0] = ped;
        slots[1] = f32::to_bits(heading) as u64;
        let _ = self.call(rva, 2, &slots);
    }

    fn set_blend(&mut self, ped: u64, blend: f32) {
        let Some(rva) = self.rva("set_blend", self.cfg.set_blend) else {
            return;
        };
        let mut slots = [0u64; 32];
        slots[0] = ped;
        slots[1] = f32::to_bits(blend) as u64;
        let _ = self.call(rva, 2, &slots);
    }

    fn set_scripted(&mut self, ped: u64) {
        let Some(rva) = self.rva("set_scripted", self.cfg.set_scripted) else {
            return;
        };
        let mut slots = [0u64; 32];
        slots[0] = ped;
        let _ = self.call(rva, 1, &slots);
    }

    fn delete(&mut self, ped: u64) {
        let Some(rva) = self.rva("delete_entity", self.cfg.delete_entity) else {
            return;
        };
        let mut slots = [0u64; 32];
        slots[0] = ped;
        let _ = self.call(rva, 1, &slots);
    }
}

/// One remote player's ped.
#[derive(Clone, Copy, Debug)]
struct Ped {
    handle: u64,
    /// The last written position; the snap rule measures from it.
    pos: [f32; 3],
    /// Whether a snapshot position was written yet (the first write after
    /// the spawn corrects the announced origin and is not counted).
    written: bool,
}

/// The proxies of every remote player.
#[derive(Default)]
pub struct Proxies {
    peds: HashMap<NetId, Ped>,
    /// Position writes above [`SNAP_M`] after a ped's first write
    /// (`MM_STATS`; the acceptance counts them over 10 minutes).
    snaps: u64,
}

impl Proxies {
    pub fn new() -> Self {
        Self::default()
    }

    /// `PlayerJoined`: spawn the ped at the announced position and
    /// heading. The joiner itself announces `[0, 0, 0]` (it has no
    /// state yet); its first snapshot corrects the ped by the snap rule.
    pub fn on_join(
        &mut self,
        backend: &mut dyn PedBackend,
        net_id: NetId,
        model: u32,
        pos: [f32; 3],
        heading: f32,
    ) {
        if self.peds.contains_key(&net_id) {
            return;
        }
        let Some(handle) = backend.spawn(model, pos, heading) else {
            return;
        };
        backend.set_scripted(handle);
        self.peds.insert(
            net_id,
            Ped {
                handle,
                pos,
                written: false,
            },
        );
    }

    /// `PlayerLeft`: delete the ped.
    pub fn on_leave(&mut self, backend: &mut dyn PedBackend, net_id: NetId) {
        if let Some(ped) = self.peds.remove(&net_id) {
            backend.delete(ped.handle);
        }
    }

    /// One shown sample of one player: the snap rule and the heading/blend
    /// writes. `Shown::Empty` writes nothing.
    pub fn apply(&mut self, backend: &mut dyn PedBackend, net_id: NetId, shown: &Shown) {
        let Some(ped) = self.peds.get_mut(&net_id) else {
            return;
        };
        let (Shown::Interpolated(s) | Shown::Extrapolated(s) | Shown::Held(s)) = shown else {
            return;
        };
        let d = [
            s.pos[0] - ped.pos[0],
            s.pos[1] - ped.pos[1],
            s.pos[2] - ped.pos[2],
        ];
        let snap = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() > SNAP_M;
        if snap && ped.written {
            self.snaps += 1;
        }
        ped.written = true;
        backend.set_coords(ped.handle, s.pos, snap);
        backend.set_heading(ped.handle, s.heading);
        backend.set_blend(ped.handle, s.blend);
        ped.pos = s.pos;
    }

    /// Every world frame: sample every track at the server time and apply
    /// (the caller owns the tracks; this only reads them).
    pub fn drive(
        &mut self,
        backend: &mut dyn PedBackend,
        tracks: &mut HashMap<NetId, RemoteTrack>,
        now_ms: f64,
    ) {
        for (net_id, track) in tracks.iter_mut() {
            let shown = track.sample_at(now_ms);
            self.apply(backend, *net_id, &shown);
        }
    }

    /// Snaps counted so far (`MM_STATS`).
    pub fn snaps(&self) -> u64 {
        self.snaps
    }

    /// The live ped count (the overlay and the tests).
    pub fn len(&self) -> usize {
        self.peds.len()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use mm_sim::interp::Sample;

    /// Records every call; the ped handles are spawn-ordered counters.
    #[derive(Default)]
    struct Recording {
        spawned: Vec<(u32, [f32; 3], f32)>,
        scripted: Vec<u64>,
        coords: Vec<(u64, [f32; 3], bool)>,
        headings: Vec<(u64, f32)>,
        blends: Vec<(u64, f32)>,
        deleted: Vec<u64>,
        next: u64,
    }

    impl PedBackend for Recording {
        fn spawn(&mut self, model: u32, pos: [f32; 3], heading: f32) -> Option<u64> {
            self.next += 1;
            self.spawned.push((model, pos, heading));
            Some(self.next)
        }
        fn set_coords(&mut self, ped: u64, pos: [f32; 3], snap: bool) {
            self.coords.push((ped, pos, snap));
        }
        fn set_heading(&mut self, ped: u64, heading: f32) {
            self.headings.push((ped, heading));
        }
        fn set_blend(&mut self, ped: u64, blend: f32) {
            self.blends.push((ped, blend));
        }
        fn set_scripted(&mut self, ped: u64) {
            self.scripted.push(ped);
        }
        fn delete(&mut self, ped: u64) {
            self.deleted.push(ped);
        }
    }

    fn sample(x: f32, heading: f32, blend: f32) -> Sample {
        Sample {
            t_ms: 0.0,
            pos: [x, 0.0, 0.0],
            vel: [0.0; 3],
            heading,
            blend,
        }
    }

    /// Join spawns one ped with the model and the scripted flag; leave
    /// deletes exactly that ped.
    #[test]
    fn join_spawns_and_leave_deletes() {
        let mut backend = Recording::default();
        let mut proxies = Proxies::new();
        proxies.on_join(&mut backend, 7, 0x1234, [0.0; 3], 0.0);
        assert_eq!(backend.spawned, vec![(0x1234, [0.0; 3], 0.0)]);
        assert_eq!(backend.scripted, vec![1]);
        assert_eq!(proxies.len(), 1);
        // A duplicate join does not spawn twice.
        proxies.on_join(&mut backend, 7, 0x1234, [0.0; 3], 0.0);
        assert_eq!(backend.spawned.len(), 1);
        proxies.on_leave(&mut backend, 7);
        assert_eq!(backend.deleted, vec![1]);
        assert_eq!(proxies.len(), 0);
        // An unknown leave deletes nothing.
        proxies.on_leave(&mut backend, 7);
        assert_eq!(backend.deleted.len(), 1);
    }

    /// The snap rule: above 5 m the write is a snap, at or below it a
    /// correction; heading and blend ride along every frame.
    #[test]
    fn snap_rule_and_per_frame_writes() {
        let mut backend = Recording::default();
        let mut proxies = Proxies::new();
        proxies.on_join(&mut backend, 1, 0, [0.0; 3], 0.0);
        // First write from the spawn position: the distance is large.
        let far = Shown::Interpolated(sample(50.0, 1.0, 0.5));
        proxies.apply(&mut backend, 1, &far);
        assert_eq!(backend.coords.last(), Some(&(1, [50.0, 0.0, 0.0], true)));
        assert_eq!(backend.headings.last(), Some(&(1, 1.0)));
        assert_eq!(backend.blends.last(), Some(&(1, 0.5)));
        // 4 m from the last written position: a correction, not a snap.
        let near = Shown::Interpolated(sample(54.0, 1.1, 0.6));
        proxies.apply(&mut backend, 1, &near);
        assert_eq!(backend.coords.last(), Some(&(1, [54.0, 0.0, 0.0], false)));
        // Exactly 5 m: still a correction (the rule is "more than 5").
        let edge = Shown::Interpolated(sample(59.0, 1.2, 0.7));
        proxies.apply(&mut backend, 1, &edge);
        assert_eq!(backend.coords.last(), Some(&(1, [59.0, 0.0, 0.0], false)));
        // 5.001 m: a snap.
        let over = Shown::Interpolated(sample(64.001, 1.3, 0.8));
        proxies.apply(&mut backend, 1, &over);
        assert_eq!(backend.coords.last(), Some(&(1, [64.001, 0.0, 0.0], true)));
        // The first write (spawn origin -> 50 m) is not counted; the
        // 5.001 m jump is the only counted snap.
        assert_eq!(proxies.snaps(), 1);
        // Empty writes nothing.
        let before = backend.coords.len();
        proxies.apply(&mut backend, 1, &Shown::Empty);
        assert_eq!(backend.coords.len(), before);
        // An unknown player writes nothing.
        proxies.apply(&mut backend, 2, &Shown::Interpolated(sample(0.0, 0.0, 0.0)));
        assert_eq!(backend.coords.len(), before);
    }

    /// `drive` samples every track and applies what it shows.
    #[test]
    fn drive_samples_the_tracks() {
        let mut backend = Recording::default();
        let mut proxies = Proxies::new();
        let mut tracks: HashMap<NetId, RemoteTrack> = HashMap::new();
        let mut track = RemoteTrack::new();
        // Two samples 50 ms apart (one server tick); the shown time is
        // `now - delay`, so a far-future `now` shows the last sample.
        track.push(
            Sample {
                t_ms: 0.0,
                pos: [0.0, 0.0, 0.0],
                vel: [0.0; 3],
                heading: 0.0,
                blend: 0.0,
            },
            100.0,
        );
        track.push(
            Sample {
                t_ms: 50.0,
                pos: [1.0, 0.0, 0.0],
                vel: [20.0, 0.0, 0.0],
                heading: 0.5,
                blend: 0.9,
            },
            150.0,
        );
        tracks.insert(3, track);
        proxies.on_join(&mut backend, 3, 0xABCD, [1.0, 0.0, 0.0], 0.5);
        proxies.drive(&mut backend, &mut tracks, 10_000.0);
        // The ped exists and was driven at least once (the track's newest
        // sample shows at now - delay).
        assert_eq!(proxies.len(), 1);
        assert!(!backend.coords.is_empty());
        assert!(
            backend
                .headings
                .iter()
                .any(|(_, h)| (*h - 0.5).abs() < 1e-3)
        );
        assert!(backend.blends.iter().any(|(_, b)| (*b - 0.9).abs() < 1e-3));
    }

    /// A backend with every RVA 0 logs once per native and calls nothing;
    /// the spawn fails, so no ped is stored.
    #[test]
    fn zero_rvas_call_nothing() {
        let mut backend = NativeBackend::new(NativesConfig::default(), None);
        let mut proxies = Proxies::new();
        proxies.on_join(&mut backend, 1, 5, [0.0; 3], 0.0);
        assert_eq!(proxies.len(), 0);
        assert_eq!(backend.logged.len(), 1);
        assert!(backend.logged.contains("create_ped"));
        // A second join logs nothing more (once per native).
        proxies.on_join(&mut backend, 2, 5, [0.0; 3], 0.0);
        assert_eq!(backend.logged.len(), 1);
    }

    /// The hand-rolled TOML parser: the `[natives]` section, hex and
    /// decimal values, comments, unknown keys; a missing file is zeros.
    #[test]
    fn toml_parser() {
        let text = "\
[build]
exe_blake3 = \"abc\"

[natives]
# the RVAs native discovery finds
create_ped = 0x1230
set_coords = 0x10
set_heading = 16
set_blend = 0x20
delete_entity = 0x30
set_scripted = 0x40
create_vehicle = 0x50
set_vehicle_transform = 0x60
scripted_flag_offset = 0x18
unused_key = 0x99
";
        let cfg = NativesConfig::parse(text);
        assert_eq!(
            cfg,
            NativesConfig {
                create_ped: 0x1230,
                set_coords: 0x10,
                set_heading: 16,
                set_blend: 0x20,
                delete_entity: 0x30,
                set_scripted: 0x40,
                create_vehicle: 0x50,
                set_vehicle_transform: 0x60,
                scripted_flag_offset: 0x18,
            }
        );
        // A missing file: the zero config.
        let missing = std::env::temp_dir().join("mm-proxies-missing.toml");
        let _ = std::fs::remove_file(&missing);
        assert_eq!(NativesConfig::load(&missing), NativesConfig::default());
        // A real round trip.
        std::fs::write(&missing, text).unwrap();
        assert_eq!(NativesConfig::load(&missing), cfg);
        let _ = std::fs::remove_file(&missing);
    }
}

//! Server world state: players, vehicles, the tick counter and net ids.

use std::collections::HashMap;

use mm_protocol::{NetId, PlayerState, VehicleState, WorldState};
use mm_sim::lagcomp::History;

/// One connected player.
pub struct Player {
    pub net_id: NetId,
    /// The transport's client id (renet).
    pub client: u64,
    pub name: String,
    pub bucket: u32,
    /// The last accepted state, quantized exactly as the client sent it.
    pub last: Option<PlayerState>,
    pub last_seq: u32,
    /// Position of the last accepted state in metres; the validation anchor.
    pub last_ok_pos: [f32; 3],
    pub last_ok_tick: u32,
    /// Ticks of speed violations, for the "3 in 10 s" log.
    pub violations: Vec<u32>,
    /// Set when the server sent `Respawn`; allows exactly one teleport.
    pub respawn_pending: bool,
    /// Ticks of `Chat` inside the rate window; the excess drops.
    pub chat_recent: Vec<u32>,
    /// True while the current window's chat drop is logged.
    pub chat_drop_logged: bool,
    /// Ticks of `Shot` inside the rate window.
    pub shot_recent: Vec<u32>,
    /// True while the current window's shot drop is logged.
    pub shot_drop_logged: bool,
    /// chats the rate limit dropped (counted; the window's log
    /// carries the running total).
    pub chat_dropped: u32,
    /// shots the rate limit dropped (counted).
    pub shot_dropped: u32,
    /// the victim's health; an accepted `Hit` lowers it, at 0 the
    /// server sends `Respawn` and the health resets for the next life.
    pub health: u16,
}

/// One spawned vehicle.
pub struct Vehicle {
    pub net_id: NetId,
    /// The player whose `VehicleState` the server accepts; `None` when the
    /// server holds the last state.
    pub owner: Option<NetId>,
    pub last: Option<VehicleState>,
    pub last_seq: u32,
    pub bucket: u32,
}

pub struct World {
    pub tick: u32,
    pub players: HashMap<NetId, Player>,
    pub vehicles: HashMap<NetId, Vehicle>,
    pub history: History,
    /// Shared net id counter for players and vehicles; 0 is never used.
    pub next_net_id: u16,
    /// The world's time and weather: the server owns it, broadcasts
    /// it every second, and admin commands change it.
    pub state: WorldState,
}

impl World {
    pub fn new() -> Self {
        Self {
            tick: 0,
            players: HashMap::new(),
            vehicles: HashMap::new(),
            history: History::new(),
            next_net_id: 1,
            state: WorldState::default(),
        }
    }

    /// The next free net id (players and vehicles share the counter).
    pub fn alloc_net_id(&mut self) -> NetId {
        let id = self.next_net_id;
        // Wrapping back to 0 would reuse 0; skip to 1 instead.
        self.next_net_id = self.next_net_id.wrapping_add(1).max(1);
        id
    }

    /// The player behind a transport client id.
    pub fn by_client(&self, client: u64) -> Option<&Player> {
        self.players.values().find(|p| p.client == client)
    }

    /// The player behind a transport client id, mutably.
    pub fn by_client_mut(&mut self, client: u64) -> Option<&mut Player> {
        self.players.values_mut().find(|p| p.client == client)
    }

    /// Admin: moves a player to another bucket (test helper and future
    /// session logic).
    pub fn set_bucket(&mut self, net_id: NetId, bucket: u32) {
        if let Some(p) = self.players.get_mut(&net_id) {
            p.bucket = bucket;
        }
    }
}

impl Default for World {
    fn default() -> Self {
        Self::new()
    }
}

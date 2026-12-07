//! The MM protocol messages. All numbers are little endian on the wire.

/// A player or vehicle identifier. Shared counter, 0 is never used.
pub type NetId = u16;

/// A server tick (20 Hz).
pub type ServerTick = u32;

/// Protocol version; mismatched clients are disconnected.
pub const PROTOCOL_VERSION: u16 = 1;

/// Per-player state bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Flags(pub u16);

impl Flags {
    pub const AIMING: u16 = 1 << 0;
    pub const CROUCHING: u16 = 1 << 1;
    pub const SPRINTING: u16 = 1 << 2;
    pub const IN_VEHICLE: u16 = 1 << 3;
    pub const DEAD: u16 = 1 << 4;
    pub const CUTSCENE: u16 = 1 << 5;

    pub fn has(self, bit: u16) -> bool {
        self.0 & bit != 0
    }
}

/// One player's state. Sent unreliably at up to 20 Hz.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerState {
    pub net_id: NetId,
    /// The sender's own counter, +1 per message.
    pub seq: u32,
    /// The sender's estimate of the server tick when sent.
    pub tick: ServerTick,
    /// Position in millimetres.
    pub pos: [i32; 3],
    pub heading: u16,
    /// Velocity in cm/s.
    pub vel: [i16; 3],
    pub blend: u8,
    pub flags: Flags,
    pub model: u32,
    pub weapon: u32,
    /// (vehicle net id, seat) when `IN_VEHICLE`.
    pub vehicle: Option<(NetId, u8)>,
}

/// One vehicle's state, sent by its current owner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VehicleState {
    pub net_id: NetId,
    pub seq: u32,
    pub tick: ServerTick,
    pub model: u32,
    /// Position in millimetres.
    pub pos: [i32; 3],
    /// Quaternion, each component scaled by 32767.
    pub rot: [i16; 4],
    /// Velocity in cm/s.
    pub vel: [i16; 3],
    /// -127..127.
    pub throttle: i8,
    pub brake: u8,
    pub steer: i8,
    pub handbrake: bool,
    /// Bit per door: open.
    pub doors: u8,
    /// 0..255, coarse.
    pub damage: u8,
}

/// Reliable, ordered messages (channel 0).
#[derive(Clone, Debug, PartialEq)]
pub enum Reliable {
    /// Client to server, first message.
    Hello {
        protocol: u16,
        name: String,
    },
    /// Server to client.
    Welcome {
        net_id: NetId,
        tick: ServerTick,
        bucket: u32,
    },
    PlayerJoined {
        net_id: NetId,
        name: String,
        model: u32,
        /// Spawn position (mm). The joiner itself announces `[0, 0, 0]`
        /// (it has no state yet); the first snapshot corrects the ped.
        pos: [i32; 3],
        /// Spawn heading (u16 quantisation).
        heading: u16,
    },
    PlayerLeft {
        net_id: NetId,
    },
    ServerTime {
        tick: ServerTick,
        sent_at_ms: u64,
    },
    /// Text at most 256 bytes.
    Chat {
        from: NetId,
        text: String,
    },
    SpawnVehicle {
        net_id: NetId,
        model: u32,
        pos: [i32; 3],
        heading: u16,
        owner: NetId,
    },
    EnterVehicle {
        player: NetId,
        vehicle: NetId,
        seat: u8,
    },
    ExitVehicle {
        player: NetId,
        vehicle: NetId,
    },
    OwnerChanged {
        vehicle: NetId,
        owner: Option<NetId>,
    },
    Shot {
        shooter: NetId,
        tick_at_view: ServerTick,
        origin: [i32; 3],
        dir: [i16; 3],
        weapon: u32,
        claimed: Option<(NetId, u8)>,
    },
    Hit {
        attacker: NetId,
        victim: NetId,
        weapon: u32,
        bone: u8,
        damage: u16,
    },
    Respawn {
        net_id: NetId,
        pos: [i32; 3],
        heading: u16,
    },
    SetBucket {
        net_id: NetId,
        bucket: u32,
    },
    WorldState {
        hour: u8,
        minute: u8,
        weather: u32,
    },
    Correction {
        net_id: NetId,
        pos: [i32; 3],
        heading: u16,
        hard: bool,
    },
}

/// Unreliable messages (channel 1).
#[derive(Clone, Debug, PartialEq)]
pub enum Unreliable {
    Player(PlayerState),
    Vehicle(VehicleState),
    /// Server to client: several states in one datagram.
    Snapshot {
        tick: ServerTick,
        players: Vec<PlayerState>,
        vehicles: Vec<VehicleState>,
    },
}

/// The world's time and weather: the server owns it and
/// broadcasts it; MM writes it into the game once the RVAs are
/// found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorldState {
    /// Hour of day, 0..23.
    pub hour: u8,
    /// Minute of hour, 0..59.
    pub minute: u8,
    /// The weather hash the game uses.
    pub weather: u32,
}

impl Default for WorldState {
    fn default() -> Self {
        Self {
            hour: 12,
            minute: 0,
            weather: 0,
        }
    }
}

impl From<WorldState> for Reliable {
    fn from(s: WorldState) -> Self {
        Reliable::WorldState {
            hour: s.hour,
            minute: s.minute,
            weather: s.weather,
        }
    }
}

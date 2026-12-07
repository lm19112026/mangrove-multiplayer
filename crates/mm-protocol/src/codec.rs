//! Hand-written codec: exact bytes, no serde.
//!
//! Rules: the first byte is the kind; integers are little endian; `bool` is
//! one byte (0/1); `Option<T>` is one byte (0 none, 1 some) then T; `String`
//! is a u16 length then UTF-8 bytes (chat ≤ 256 bytes, name ≤ 32 bytes);
//! `Vec<T>` is a u16 count then the items. Decoding must consume exactly all
//! bytes, else `Trailing`.

use crate::msg::*;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum DecodeError {
    #[error("message too short")]
    Short,
    #[error("unknown message kind {0}")]
    Kind(u8),
    #[error("bad utf-8 in a string")]
    Utf8,
    #[error("string longer than {0}")]
    TooLong(usize),
    #[error("trailing bytes")]
    Trailing,
}

/// Name length limit.
const MAX_NAME: usize = 32;
/// Chat text length limit.
const MAX_CHAT: usize = 256;

// ---------------------------------------------------------------- encoding

fn put_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

fn put_i8(out: &mut Vec<u8>, v: i8) {
    out.push(v as u8);
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_i16(out: &mut Vec<u8>, v: i16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bool(out: &mut Vec<u8>, v: bool) {
    out.push(u8::from(v));
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_u16(out, s.len() as u16);
    out.extend_from_slice(s.as_bytes());
}

fn put_opt_id(out: &mut Vec<u8>, v: Option<NetId>) {
    match v {
        None => put_u8(out, 0),
        Some(id) => {
            put_u8(out, 1);
            put_u16(out, id);
        }
    }
}

fn put_player(out: &mut Vec<u8>, s: &PlayerState) {
    put_u16(out, s.net_id);
    put_u32(out, s.seq);
    put_u32(out, s.tick);
    for p in s.pos {
        put_i32(out, p);
    }
    put_u16(out, s.heading);
    for v in s.vel {
        put_i16(out, v);
    }
    put_u8(out, s.blend);
    put_u16(out, s.flags.0);
    put_u32(out, s.model);
    put_u32(out, s.weapon);
    match s.vehicle {
        None => put_u8(out, 0),
        Some((id, seat)) => {
            put_u8(out, 1);
            put_u16(out, id);
            put_u8(out, seat);
        }
    }
}

fn put_vehicle(out: &mut Vec<u8>, s: &VehicleState) {
    put_u16(out, s.net_id);
    put_u32(out, s.seq);
    put_u32(out, s.tick);
    put_u32(out, s.model);
    for p in s.pos {
        put_i32(out, p);
    }
    for r in s.rot {
        put_i16(out, r);
    }
    for v in s.vel {
        put_i16(out, v);
    }
    put_i8(out, s.throttle);
    put_u8(out, s.brake);
    put_i8(out, s.steer);
    put_bool(out, s.handbrake);
    put_u8(out, s.doors);
    put_u8(out, s.damage);
}

/// Encode a reliable message, appending to `out`.
pub fn encode_reliable(m: &Reliable, out: &mut Vec<u8>) {
    match m {
        Reliable::Hello { protocol, name } => {
            put_u8(out, 1);
            put_u16(out, *protocol);
            put_str(out, name);
        }
        Reliable::Welcome {
            net_id,
            tick,
            bucket,
        } => {
            put_u8(out, 2);
            put_u16(out, *net_id);
            put_u32(out, *tick);
            put_u32(out, *bucket);
        }
        Reliable::PlayerJoined {
            net_id,
            name,
            model,
            pos,
            heading,
        } => {
            put_u8(out, 3);
            put_u16(out, *net_id);
            put_str(out, name);
            put_u32(out, *model);
            for v in pos {
                put_i32(out, *v);
            }
            put_u16(out, *heading);
        }
        Reliable::PlayerLeft { net_id } => {
            put_u8(out, 4);
            put_u16(out, *net_id);
        }
        Reliable::ServerTime { tick, sent_at_ms } => {
            put_u8(out, 5);
            put_u32(out, *tick);
            put_u64(out, *sent_at_ms);
        }
        Reliable::Chat { from, text } => {
            put_u8(out, 6);
            put_u16(out, *from);
            put_str(out, text);
        }
        Reliable::SpawnVehicle {
            net_id,
            model,
            pos,
            heading,
            owner,
        } => {
            put_u8(out, 7);
            put_u16(out, *net_id);
            put_u32(out, *model);
            for p in pos {
                put_i32(out, *p);
            }
            put_u16(out, *heading);
            put_u16(out, *owner);
        }
        Reliable::EnterVehicle {
            player,
            vehicle,
            seat,
        } => {
            put_u8(out, 8);
            put_u16(out, *player);
            put_u16(out, *vehicle);
            put_u8(out, *seat);
        }
        Reliable::ExitVehicle { player, vehicle } => {
            put_u8(out, 9);
            put_u16(out, *player);
            put_u16(out, *vehicle);
        }
        Reliable::OwnerChanged { vehicle, owner } => {
            put_u8(out, 10);
            put_u16(out, *vehicle);
            put_opt_id(out, *owner);
        }
        Reliable::Shot {
            shooter,
            tick_at_view,
            origin,
            dir,
            weapon,
            claimed,
        } => {
            put_u8(out, 11);
            put_u16(out, *shooter);
            put_u32(out, *tick_at_view);
            for o in origin {
                put_i32(out, *o);
            }
            for d in dir {
                put_i16(out, *d);
            }
            put_u32(out, *weapon);
            match claimed {
                None => put_u8(out, 0),
                Some((victim, bone)) => {
                    put_u8(out, 1);
                    put_u16(out, *victim);
                    put_u8(out, *bone);
                }
            }
        }
        Reliable::Hit {
            attacker,
            victim,
            weapon,
            bone,
            damage,
        } => {
            put_u8(out, 12);
            put_u16(out, *attacker);
            put_u16(out, *victim);
            put_u32(out, *weapon);
            put_u8(out, *bone);
            put_u16(out, *damage);
        }
        Reliable::Respawn {
            net_id,
            pos,
            heading,
        } => {
            put_u8(out, 13);
            put_u16(out, *net_id);
            for p in pos {
                put_i32(out, *p);
            }
            put_u16(out, *heading);
        }
        Reliable::SetBucket { net_id, bucket } => {
            put_u8(out, 14);
            put_u16(out, *net_id);
            put_u32(out, *bucket);
        }
        Reliable::WorldState {
            hour,
            minute,
            weather,
        } => {
            put_u8(out, 15);
            put_u8(out, *hour);
            put_u8(out, *minute);
            put_u32(out, *weather);
        }
        Reliable::Correction {
            net_id,
            pos,
            heading,
            hard,
        } => {
            put_u8(out, 16);
            put_u16(out, *net_id);
            for p in pos {
                put_i32(out, *p);
            }
            put_u16(out, *heading);
            put_bool(out, *hard);
        }
    }
}

/// Encode an unreliable message, appending to `out`.
pub fn encode_unreliable(m: &Unreliable, out: &mut Vec<u8>) {
    match m {
        Unreliable::Player(s) => {
            put_u8(out, 1);
            put_player(out, s);
        }
        Unreliable::Vehicle(s) => {
            put_u8(out, 2);
            put_vehicle(out, s);
        }
        Unreliable::Snapshot {
            tick,
            players,
            vehicles,
        } => {
            put_u8(out, 3);
            put_u32(out, *tick);
            put_u16(out, players.len() as u16);
            for p in players {
                put_player(out, p);
            }
            put_u16(out, vehicles.len() as u16);
            for v in vehicles {
                put_vehicle(out, v);
            }
        }
    }
}

// ---------------------------------------------------------------- decoding

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, i: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.i + n > self.b.len() {
            return Err(DecodeError::Short);
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let s = self.take(N)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.array::<1>()?[0])
    }

    fn i8(&mut self) -> Result<i8, DecodeError> {
        Ok(self.u8()? as i8)
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn i16(&mut self) -> Result<i16, DecodeError> {
        Ok(i16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32, DecodeError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn bool(&mut self) -> Result<bool, DecodeError> {
        Ok(self.u8()? != 0)
    }

    fn string(&mut self, max: usize) -> Result<String, DecodeError> {
        let len = self.u16()? as usize;
        if len > max {
            return Err(DecodeError::TooLong(max));
        }
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| DecodeError::Utf8)
    }

    fn pos(&mut self) -> Result<[i32; 3], DecodeError> {
        Ok([self.i32()?, self.i32()?, self.i32()?])
    }

    fn done(&self) -> bool {
        self.i >= self.b.len()
    }
}

fn player_state(r: &mut Reader<'_>) -> Result<PlayerState, DecodeError> {
    let net_id = r.u16()?;
    let seq = r.u32()?;
    let tick = r.u32()?;
    let pos = r.pos()?;
    let heading = r.u16()?;
    let vel = [r.i16()?, r.i16()?, r.i16()?];
    let blend = r.u8()?;
    let flags = Flags(r.u16()?);
    let model = r.u32()?;
    let weapon = r.u32()?;
    let vehicle = if r.u8()? == 0 {
        None
    } else {
        Some((r.u16()?, r.u8()?))
    };
    Ok(PlayerState {
        net_id,
        seq,
        tick,
        pos,
        heading,
        vel,
        blend,
        flags,
        model,
        weapon,
        vehicle,
    })
}

fn vehicle_state(r: &mut Reader<'_>) -> Result<VehicleState, DecodeError> {
    let net_id = r.u16()?;
    let seq = r.u32()?;
    let tick = r.u32()?;
    let model = r.u32()?;
    let pos = r.pos()?;
    let rot = [r.i16()?, r.i16()?, r.i16()?, r.i16()?];
    let vel = [r.i16()?, r.i16()?, r.i16()?];
    let throttle = r.i8()?;
    let brake = r.u8()?;
    let steer = r.i8()?;
    let handbrake = r.bool()?;
    let doors = r.u8()?;
    let damage = r.u8()?;
    Ok(VehicleState {
        net_id,
        seq,
        tick,
        model,
        pos,
        rot,
        vel,
        throttle,
        brake,
        steer,
        handbrake,
        doors,
        damage,
    })
}

/// Decode one reliable message; the input must be exactly one message.
pub fn decode_reliable(b: &[u8]) -> Result<Reliable, DecodeError> {
    let mut r = Reader::new(b);
    let kind = r.u8()?;
    let m = match kind {
        1 => Reliable::Hello {
            protocol: r.u16()?,
            name: r.string(MAX_NAME)?,
        },
        2 => Reliable::Welcome {
            net_id: r.u16()?,
            tick: r.u32()?,
            bucket: r.u32()?,
        },
        3 => {
            let net_id = r.u16()?;
            let name = r.string(MAX_NAME)?;
            let model = r.u32()?;
            let mut pos = [0i32; 3];
            for v in &mut pos {
                *v = r.i32()?;
            }
            let heading = r.u16()?;
            Reliable::PlayerJoined {
                net_id,
                name,
                model,
                pos,
                heading,
            }
        }
        4 => Reliable::PlayerLeft { net_id: r.u16()? },
        5 => Reliable::ServerTime {
            tick: r.u32()?,
            sent_at_ms: r.u64()?,
        },
        6 => Reliable::Chat {
            from: r.u16()?,
            text: r.string(MAX_CHAT)?,
        },
        7 => Reliable::SpawnVehicle {
            net_id: r.u16()?,
            model: r.u32()?,
            pos: r.pos()?,
            heading: r.u16()?,
            owner: r.u16()?,
        },
        8 => Reliable::EnterVehicle {
            player: r.u16()?,
            vehicle: r.u16()?,
            seat: r.u8()?,
        },
        9 => Reliable::ExitVehicle {
            player: r.u16()?,
            vehicle: r.u16()?,
        },
        10 => {
            let vehicle = r.u16()?;
            let owner = if r.u8()? == 0 { None } else { Some(r.u16()?) };
            Reliable::OwnerChanged { vehicle, owner }
        }
        11 => {
            let shooter = r.u16()?;
            let tick_at_view = r.u32()?;
            let origin = r.pos()?;
            let dir = [r.i16()?, r.i16()?, r.i16()?];
            let weapon = r.u32()?;
            let claimed = if r.u8()? == 0 {
                None
            } else {
                Some((r.u16()?, r.u8()?))
            };
            Reliable::Shot {
                shooter,
                tick_at_view,
                origin,
                dir,
                weapon,
                claimed,
            }
        }
        12 => Reliable::Hit {
            attacker: r.u16()?,
            victim: r.u16()?,
            weapon: r.u32()?,
            bone: r.u8()?,
            damage: r.u16()?,
        },
        13 => Reliable::Respawn {
            net_id: r.u16()?,
            pos: r.pos()?,
            heading: r.u16()?,
        },
        14 => Reliable::SetBucket {
            net_id: r.u16()?,
            bucket: r.u32()?,
        },
        15 => Reliable::WorldState {
            hour: r.u8()?,
            minute: r.u8()?,
            weather: r.u32()?,
        },
        16 => Reliable::Correction {
            net_id: r.u16()?,
            pos: r.pos()?,
            heading: r.u16()?,
            hard: r.bool()?,
        },
        k => return Err(DecodeError::Kind(k)),
    };
    if !r.done() {
        return Err(DecodeError::Trailing);
    }
    Ok(m)
}

/// Decode one unreliable message; the input must be exactly one message.
pub fn decode_unreliable(b: &[u8]) -> Result<Unreliable, DecodeError> {
    let mut r = Reader::new(b);
    let kind = r.u8()?;
    let m = match kind {
        1 => Unreliable::Player(player_state(&mut r)?),
        2 => Unreliable::Vehicle(vehicle_state(&mut r)?),
        3 => {
            let tick = r.u32()?;
            let np = r.u16()?;
            let mut players = Vec::with_capacity(np as usize);
            for _ in 0..np {
                players.push(player_state(&mut r)?);
            }
            let nv = r.u16()?;
            let mut vehicles = Vec::with_capacity(nv as usize);
            for _ in 0..nv {
                vehicles.push(vehicle_state(&mut r)?);
            }
            Unreliable::Snapshot {
                tick,
                players,
                vehicles,
            }
        }
        k => return Err(DecodeError::Kind(k)),
    };
    if !r.done() {
        return Err(DecodeError::Trailing);
    }
    Ok(m)
}

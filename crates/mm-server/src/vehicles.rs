//! Vehicle ownership rules:
//! - `SpawnVehicle` from a client: the server assigns the net id, the owner
//!   is the sender, the vehicle joins the sender's bucket;
//! - `EnterVehicle { seat: 0 }` (driver seat) on an ownerless vehicle: the
//!   owner becomes that player;
//! - `ExitVehicle` of the owner: the new owner is the nearest passenger in
//!   the same vehicle (a player whose last state says `vehicle`); if none,
//!   `None` and the server holds the last state.

use crate::world::{Vehicle, World};
use mm_protocol::NetId;

/// Spawns a vehicle owned by `owner` in `bucket`; returns its net id.
pub fn spawn(w: &mut World, owner: NetId, bucket: u32) -> NetId {
    let id = w.alloc_net_id();
    w.vehicles.insert(
        id,
        Vehicle {
            net_id: id,
            owner: Some(owner),
            last: None,
            last_seq: 0,
            bucket,
        },
    );
    id
}

/// Driver seat on an ownerless vehicle: the owner becomes the sender.
/// Returns true when ownership changed.
pub fn enter(w: &mut World, player: NetId, vehicle: NetId, seat: u8) -> bool {
    let Some(p) = w.players.get(&player) else {
        return false;
    };
    let Some(v) = w.vehicles.get_mut(&vehicle) else {
        return false;
    };
    if seat == 0 && v.owner.is_none() {
        v.owner = Some(player);
        v.bucket = p.bucket;
        true
    } else {
        false
    }
}

/// The nearest passenger of `vehicle`: players whose last state lists it,
/// excluding `exclude` (the player that just left).
fn nearest_passenger(w: &World, vehicle: NetId, exclude: Option<NetId>) -> Option<NetId> {
    let vpos = w.vehicles.get(&vehicle)?.last?.pos;
    let mut best: Option<(NetId, f32)> = None;
    for p in w.players.values() {
        if Some(p.net_id) == exclude {
            continue;
        }
        let Some(s) = p.last else { continue };
        if s.vehicle.is_some_and(|(vid, _)| vid == vehicle) {
            let d = crate::interest::dist_mm(s.pos, vpos);
            if best.is_none_or(|(_, b)| d < b) {
                best = Some((p.net_id, d));
            }
        }
    }
    best.map(|(id, _)| id)
}

/// The owner left the vehicle: the nearest passenger takes over, else
/// `None` (the server holds the last state). Returns the new owner.
pub fn handover(w: &mut World, vehicle: NetId, exclude: Option<NetId>) -> Option<NetId> {
    let new_owner = nearest_passenger(w, vehicle, exclude);
    if let Some(v) = w.vehicles.get_mut(&vehicle) {
        v.owner = new_owner;
        if let Some(o) = new_owner
            && let Some(p) = w.players.get(&o)
        {
            v.bucket = p.bucket;
        }
    }
    new_owner
}

/// What an `ExitVehicle` from the owner did.
#[derive(Debug, PartialEq)]
pub struct ExitResult {
    /// True when the exiting player owned the vehicle.
    pub changed: bool,
    /// The new owner, if the ownership passed on.
    pub new_owner: Option<NetId>,
}

/// `ExitVehicle` from `player`: when the player owns the vehicle, the
/// ownership passes to the nearest passenger (or `None`).
pub fn exit(w: &mut World, player: NetId, vehicle: NetId) -> ExitResult {
    let owned = w
        .vehicles
        .get(&vehicle)
        .is_some_and(|v| v.owner == Some(player));
    if owned {
        let new_owner = handover(w, vehicle, Some(player));
        ExitResult {
            changed: true,
            new_owner,
        }
    } else {
        ExitResult {
            changed: false,
            new_owner: None,
        }
    }
}

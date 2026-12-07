//! Speed validation of received player states:
//! - on foot: max speed 12 m/s; in a vehicle: 120 m/s;
//! - the allowance is `max_speed * ticks_since_last_ok * 0.05 * 1.5`;
//! - a violation does not store the state; the server corrects the client to
//!   `last_ok_pos` and counts the violation (3 in 10 s is logged, no kick);
//! - a teleport is allowed only after the server itself sent `Respawn`
//!   (`respawn_pending`).

use crate::world::Player;
use mm_protocol::{Flags, PlayerState, quant};

/// Max speed on foot, m/s.
const FOOT_MAX_MS: f32 = 12.0;
/// Max speed in a vehicle, m/s.
const VEHICLE_MAX_MS: f32 = 120.0;
/// Slack factor on the allowance.
const SLACK: f32 = 1.5;
/// Violation window: 10 s at 20 Hz.
const VIOLATION_WINDOW_TICKS: u32 = 200;

pub enum Verdict {
    /// The state is accepted; the caller stores it.
    Accepted,
    /// Speed violation: send `Correction { hard: false }` with this position
    /// (mm) and keep the stored state.
    Corrected { pos: [i32; 3] },
}

/// Validates one state against the player's anchors; updates the anchors on
/// acceptance. `now_tick` is the server tick.
pub fn player(p: &mut Player, s: &PlayerState, now_tick: u32) -> Verdict {
    let pos_m = [
        s.pos[0] as f32 / 1000.0,
        s.pos[1] as f32 / 1000.0,
        s.pos[2] as f32 / 1000.0,
    ];
    // The first state is the baseline; always accepted.
    if p.last.is_none() {
        p.last_ok_pos = pos_m;
        p.last_ok_tick = now_tick;
        return Verdict::Accepted;
    }
    let max_ms = if s.flags.has(Flags::IN_VEHICLE) {
        VEHICLE_MAX_MS
    } else {
        FOOT_MAX_MS
    };
    let ticks = now_tick.saturating_sub(p.last_ok_tick).max(1) as f32;
    let allowance_m = max_ms * ticks * 0.05 * SLACK;
    let dx = pos_m[0] - p.last_ok_pos[0];
    let dy = pos_m[1] - p.last_ok_pos[1];
    let dz = pos_m[2] - p.last_ok_pos[2];
    let dist_m = (dx * dx + dy * dy + dz * dz).sqrt();
    if dist_m <= allowance_m {
        p.last_ok_pos = pos_m;
        p.last_ok_tick = now_tick;
        return Verdict::Accepted;
    }
    if p.respawn_pending {
        // The server sent `Respawn`: this jump is the teleport.
        p.respawn_pending = false;
        p.last_ok_pos = pos_m;
        p.last_ok_tick = now_tick;
        return Verdict::Accepted;
    }
    p.violations.push(now_tick);
    p.violations
        .retain(|t| now_tick.saturating_sub(*t) <= VIOLATION_WINDOW_TICKS);
    if p.violations.len() >= 3 {
        tracing::warn!(
            net_id = p.net_id,
            count = p.violations.len(),
            "3 speed violations in 10 s (no kick in v1)"
        );
    }
    Verdict::Corrected {
        pos: [
            quant::pos_to_i32(p.last_ok_pos[0]),
            quant::pos_to_i32(p.last_ok_pos[1]),
            quant::pos_to_i32(p.last_ok_pos[2]),
        ],
    }
}

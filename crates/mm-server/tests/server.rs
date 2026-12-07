#![allow(clippy::unwrap_used, clippy::expect_used)]

//! In-process server tests: the server loop runs on a thread bound to
//! `127.0.0.1:0`; the clients come from `mm-net`.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use mm_net::{ClientEvent, ClientNet, PROTOCOL_ID};
use mm_protocol::{self as mp, Flags, PlayerState, Reliable, Unreliable, VehicleState};
use mm_server::{ServerConfig, spawn};

const TICK: Duration = Duration::from_millis(50);
const PUMP: Duration = Duration::from_millis(5);

fn cfg() -> ServerConfig {
    ServerConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        max_clients: 8,
        radius_m: 400.0,
    }
}

/// One test client: connects, says `Hello`, learns its net id.
struct Side {
    net: ClientNet,
    net_id: u16,
    seq: u32,
    /// a `WorldState` arrived during the hello (the joiner sees the
    /// world state right after the `Welcome`).
    saw_world_state: bool,
}

impl Side {
    fn hello(addr: SocketAddr, id: u64, name: &str) -> Side {
        let mut net = ClientNet::connect(addr, id, PROTOCOL_ID).unwrap();
        let mut net_id = None;
        let mut greeted = false;
        let mut saw_world_state = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && net_id.is_none() {
            for ev in net.update(TICK).unwrap() {
                match ev {
                    ClientEvent::Connected if !greeted => {
                        net.send_reliable(&Reliable::Hello {
                            protocol: mp::PROTOCOL_VERSION,
                            name: name.into(),
                        });
                        greeted = true;
                    }
                    ClientEvent::Reliable(Reliable::Welcome { net_id: id, .. }) => {
                        net_id = Some(id);
                    }
                    ClientEvent::Reliable(Reliable::WorldState { .. }) => {
                        saw_world_state = true;
                    }
                    _ => {}
                }
            }
            net.flush().unwrap();
            std::thread::sleep(PUMP);
        }
        Side {
            net,
            net_id: net_id.expect("welcome within 3 s"),
            seq: 0,
            saw_world_state,
        }
    }

    /// One pump: update + flush, returns the events.
    fn pump(&mut self) -> Vec<ClientEvent> {
        let events = self.net.update(TICK).unwrap();
        self.net.flush().unwrap();
        events
    }

    fn send_state(&mut self, pos: [i32; 3]) {
        self.send_state_at(self.seq + 1, pos, None, Flags(0));
    }

    fn send_state_at(&mut self, seq: u32, pos: [i32; 3], vehicle: Option<(u16, u8)>, flags: Flags) {
        self.seq = self.seq.max(seq);
        let s = PlayerState {
            net_id: self.net_id,
            seq,
            tick: 0,
            pos,
            heading: 0,
            vel: [0, 0, 0],
            blend: 255,
            flags,
            model: 0,
            weapon: 0,
            vehicle,
        };
        self.net.send_unreliable(&Unreliable::Player(s));
    }

    fn send_vehicle_state(&mut self, vehicle: u16, seq: u32, pos: [i32; 3]) {
        let v = VehicleState {
            net_id: vehicle,
            seq,
            tick: 0,
            model: 1,
            pos,
            rot: [0, 0, 32767, 0],
            vel: [0, 0, 0],
            throttle: 0,
            brake: 0,
            steer: 0,
            handbrake: false,
            doors: 0,
            damage: 0,
        };
        self.net.send_unreliable(&Unreliable::Vehicle(v));
    }

    fn send_reliable(&mut self, m: &Reliable) {
        self.net.send_reliable(m);
    }

    fn send_shot(&mut self, tick_at_view: u32, dir: [i16; 3], victim: u16) {
        self.net.send_reliable(&Reliable::Shot {
            shooter: self.net_id,
            tick_at_view,
            origin: [0, 0, 900],
            dir,
            weapon: 1,
            claimed: Some((victim, 3)),
        });
    }

    /// Collects events for `secs`, calling `on_event` per event.
    fn collect(&mut self, secs: f64, mut on_event: impl FnMut(ClientEvent)) {
        let deadline = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < deadline {
            for ev in self.pump() {
                on_event(ev);
            }
            std::thread::sleep(PUMP);
        }
    }
}

#[test]
fn two_clients_see_each_other() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut b = Side::hello(srv.addr, 2, "b");

    let mut a_saw = false;
    let mut b_saw = false;
    let mut next = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !(a_saw && b_saw) {
        if Instant::now() >= next {
            a.send_state([0, 0, 0]);
            b.send_state([10_000, 0, 0]);
            next += TICK;
        }
        for ev in a.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { players, .. }) = ev
                && players.iter().any(|s| s.net_id == b.net_id)
            {
                a_saw = true;
            }
        }
        for ev in b.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { players, .. }) = ev
                && players.iter().any(|s| s.net_id == a.net_id)
            {
                b_saw = true;
            }
        }
        std::thread::sleep(PUMP);
    }
    assert!(a_saw, "a never saw b in a snapshot");
    assert!(b_saw, "b never saw a in a snapshot");
    srv.stop();
}

#[test]
fn radius_filters() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut b = Side::hello(srv.addr, 2, "b");
    let mut c = Side::hello(srv.addr, 3, "c");

    let mut saw_b = false;
    let mut next = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !saw_b {
        if Instant::now() >= next {
            a.send_state([0, 0, 0]);
            b.send_state([10_000, 0, 0]);
            // 1000 m away: outside the 400 m radius.
            c.send_state([1_000_000, 0, 0]);
            next += TICK;
        }
        for ev in a.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { players, .. }) = ev {
                if players.iter().any(|s| s.net_id == b.net_id) {
                    saw_b = true;
                }
                assert!(
                    !players.iter().any(|s| s.net_id == c.net_id),
                    "c (1000 m away) leaked into a's snapshot"
                );
            }
        }
        // b and c must pump too, or their queued states never reach the
        // server and a's snapshots stay empty.
        b.pump();
        c.pump();
        std::thread::sleep(PUMP);
    }
    assert!(saw_b, "a never saw b");
    srv.stop();
}

#[test]
fn buckets_separate() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut b = Side::hello(srv.addr, 2, "b");
    let mut c = Side::hello(srv.addr, 3, "c");

    // Sanity: while all are in bucket 0, a sees c.
    let mut saw_c_before = false;
    let mut next = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && !saw_c_before {
        if Instant::now() >= next {
            a.send_state([0, 0, 0]);
            b.send_state([10_000, 0, 0]);
            c.send_state([20_000, 0, 0]);
            next += TICK;
        }
        for ev in a.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { players, .. }) = ev
                && players.iter().any(|s| s.net_id == c.net_id)
            {
                saw_c_before = true;
            }
        }
        b.pump();
        c.pump();
        std::thread::sleep(PUMP);
    }
    assert!(saw_c_before, "a never saw c before the bucket change");

    // Move c to bucket 5; the others must stop seeing it.
    srv.set_bucket(c.net_id, 5);
    // Settle: keep pumping (a stalled machine delivers old snapshots
    // late) and remember the newest tick seen; only snapshots well past
    // it count as "after the change".
    let mut settle_tick = 0u32;
    let settle_end = Instant::now() + Duration::from_millis(300);
    while Instant::now() < settle_end {
        for side in [&mut a, &mut c] {
            for ev in side.pump() {
                if let ClientEvent::Unreliable(Unreliable::Snapshot { tick, .. }) = ev {
                    settle_tick = settle_tick.max(tick);
                }
            }
        }
        b.pump();
        std::thread::sleep(PUMP);
    }
    // Two more ticks of margin for snapshots already queued at the server.
    let after_tick = settle_tick + 2;

    let mut saw_c_after = false;
    let mut a_saw_any = false;
    let mut c_saw_a = false;
    let mut next = Instant::now();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if Instant::now() >= next {
            a.send_state([0, 0, 0]);
            c.send_state([20_000, 0, 0]);
            next += TICK;
        }
        for ev in a.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { tick, players, .. }) = ev
                && tick > after_tick
            {
                a_saw_any = true;
                if players.iter().any(|s| s.net_id == c.net_id) {
                    saw_c_after = true;
                }
            }
        }
        for ev in c.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { tick, players, .. }) = ev
                && tick > after_tick
                && players.iter().any(|s| s.net_id == a.net_id)
            {
                c_saw_a = true;
            }
        }
        std::thread::sleep(PUMP);
    }
    assert!(a_saw_any, "a received no snapshot after the bucket change");
    assert!(!saw_c_after, "c (bucket 5) still visible to a (bucket 0)");
    assert!(!c_saw_a, "a (bucket 0) still visible to c (bucket 5)");
    srv.stop();
}

#[test]
fn old_seq_dropped() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut b = Side::hello(srv.addr, 2, "b");

    // seq 5 at (5 m, 0, 0): this is the state that must be kept.
    a.send_state_at(5, [5_000, 0, 0], None, Flags(0));
    // b needs a stored state of its own, or it receives no snapshots.
    b.send_state([10_000, 0, 0]);
    let mut saw_5m = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && !saw_5m {
        a.pump();
        for ev in b.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { players, .. }) = ev
                && let Some(s) = players.iter().find(|s| s.net_id == a.net_id)
                && s.pos[0] == 5_000
            {
                saw_5m = true;
            }
        }
        std::thread::sleep(PUMP);
    }
    assert!(saw_5m, "b never saw a's seq-5 state");

    // A lower seq at a different place: dropped, the stored state stays.
    a.send_state_at(3, [50_000, 0, 0], None, Flags(0));
    let mut saw_50m = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && !saw_50m {
        a.pump();
        for ev in b.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { players, .. }) = ev
                && let Some(s) = players.iter().find(|s| s.net_id == a.net_id)
                && s.pos[0] == 50_000
            {
                saw_50m = true;
            }
        }
        std::thread::sleep(PUMP);
    }
    assert!(!saw_50m, "a state with a lower seq replaced the stored one");
    srv.stop();
}

#[test]
fn speed_violation_corrected() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut b = Side::hello(srv.addr, 2, "b");

    a.send_state([0, 0, 0]);
    // b needs a stored state of its own, or it receives no snapshots.
    b.send_state([10_000, 0, 0]);
    std::thread::sleep(Duration::from_millis(400));
    // A 100 m jump in one tick on foot: far past the 12 m/s allowance.
    a.send_state_at(2, [100_000, 0, 0], None, Flags(0));

    let mut correction: Option<Reliable> = None;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && correction.is_none() {
        for ev in a.pump() {
            if let ClientEvent::Reliable(r @ Reliable::Correction { .. }) = ev {
                correction = Some(r);
            }
        }
        std::thread::sleep(PUMP);
    }
    let Reliable::Correction {
        net_id, pos, hard, ..
    } = correction.expect("no correction")
    else {
        unreachable!()
    };
    assert_eq!(net_id, a.net_id);
    assert!(!hard, "correction must be soft");
    assert_eq!(pos, [0, 0, 0], "correction must point at last_ok_pos");

    // The stored position is unchanged: b keeps seeing a at the origin.
    let mut saw_jump = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && !saw_jump {
        for ev in b.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { players, .. }) = ev
                && let Some(s) = players.iter().find(|s| s.net_id == a.net_id)
                && s.pos[0] > 5_000
            {
                saw_jump = true;
            }
        }
        std::thread::sleep(PUMP);
    }
    assert!(!saw_jump, "the violating state was stored");
    srv.stop();
}

#[test]
fn owner_hand_over() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut b = Side::hello(srv.addr, 2, "b");

    // a spawns a vehicle; both learn its net id and that a owns it.
    a.send_reliable(&Reliable::SpawnVehicle {
        net_id: 0,
        model: 1,
        pos: [0, 0, 0],
        heading: 0,
        owner: 0,
    });
    let mut vehicle = None;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && vehicle.is_none() {
        for ev in a.pump() {
            if let ClientEvent::Reliable(Reliable::SpawnVehicle { net_id, owner, .. }) = ev
                && owner == a.net_id
            {
                vehicle = Some(net_id);
            }
        }
        std::thread::sleep(PUMP);
    }
    let vehicle = vehicle.expect("no SpawnVehicle relayed");
    // Drain b so both sides are synchronised.
    b.collect(0.2, |_| {});

    // b sits in as a passenger, a drives (and puts the vehicle state out).
    b.send_state_at(
        1,
        [2_000, 0, 0],
        Some((vehicle, 1)),
        Flags(Flags::IN_VEHICLE),
    );
    a.send_state_at(1, [0, 0, 0], Some((vehicle, 0)), Flags(Flags::IN_VEHICLE));
    a.send_vehicle_state(vehicle, 1, [0, 0, 0]);
    // Flush the states before the exit: reliable messages can overtake
    // unreliably queued ones otherwise.
    let flush_until = Instant::now() + Duration::from_millis(300);
    while Instant::now() < flush_until {
        a.pump();
        b.pump();
        std::thread::sleep(PUMP);
    }

    // a (the owner) exits: the ownership must pass to b.
    a.send_reliable(&Reliable::ExitVehicle {
        player: a.net_id,
        vehicle,
    });
    let mut handover: Option<Option<u16>> = None;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && handover.is_none() {
        // a must pump too: the ExitVehicle only leaves on a flush.
        a.pump();
        for ev in b.pump() {
            if let ClientEvent::Reliable(Reliable::OwnerChanged {
                vehicle: v, owner, ..
            }) = ev
                && v == vehicle
            {
                handover = Some(owner);
            }
        }
        std::thread::sleep(PUMP);
    }
    assert_eq!(
        handover,
        Some(Some(b.net_id)),
        "ownership did not pass to the passenger"
    );

    // States from the old driver are ignored; b's states are stored.
    // (b's seq must beat the vehicle's last_seq of 1 from a's state.)
    a.send_vehicle_state(vehicle, 90, [10_000, 0, 0]);
    b.send_vehicle_state(vehicle, 2, [5_000, 0, 0]);
    let mut saw_b_pos = false;
    let mut saw_a_pos = false;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && !(saw_b_pos && saw_a_pos) {
        a.pump();
        for ev in b.pump() {
            if let ClientEvent::Unreliable(Unreliable::Snapshot { vehicles, .. }) = ev
                && let Some(v) = vehicles.iter().find(|v| v.net_id == vehicle)
            {
                if v.pos[0] == 5_000 {
                    saw_b_pos = true;
                }
                if v.pos[0] == 10_000 {
                    saw_a_pos = true;
                }
            }
        }
        std::thread::sleep(PUMP);
    }
    assert!(saw_b_pos, "b's vehicle state never arrived");
    assert!(!saw_a_pos, "the old driver's vehicle state was stored");
    srv.stop();
}

#[test]
fn lag_comp_hit() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut b = Side::hello(srv.addr, 2, "b");

    // b stands still for 2 s, then walks along +y at 8 m/s (400 mm per
    // state). a shoots from (0, 0, 0.9 m) towards (10 m, y, 0.9 m):
    // - shot 1 (~1 s) claims the 150-ms-old place: accepted (b stands);
    // - shot 2 (~4 s) claims the 400-ms-old place: the rewind cap makes the
    //   server use the 250-ms-old place, so it must be refused.
    let start = Instant::now();
    let mut next = start;
    let mut b_seq = 0u32;
    let mut a_seq = 0u32;
    let mut y_mm = 0i32;
    let mut shot1_done = false;
    let mut shot2_done = false;
    let mut hits = 0u32;

    while start.elapsed() < Duration::from_secs(6) {
        let walking = start.elapsed() >= Duration::from_secs(2);
        if Instant::now() >= next {
            if walking {
                y_mm += 400;
            }
            b_seq += 1;
            b.send_state_at(b_seq, [10_000, y_mm, 0], None, Flags(0));
            // a stays put; it needs a stored state to receive snapshots.
            a_seq += 1;
            a.send_state_at(a_seq, [0, 0, 0], None, Flags(0));
            next += TICK;
        }
        for ev in a.pump() {
            match ev {
                ClientEvent::Reliable(Reliable::Hit { victim, .. }) if victim == b.net_id => {
                    hits += 1;
                }
                ClientEvent::Unreliable(Unreliable::Snapshot { tick, players, .. }) => {
                    let Some(s) = players.iter().find(|s| s.net_id == b.net_id) else {
                        continue;
                    };
                    // Shot 1: aim at b's 150-ms-old place (standing, y = 0).
                    if !shot1_done && !walking && start.elapsed() >= Duration::from_secs(1) {
                        a.send_shot(tick - 3, dir_to([10_000, 0, 0]), b.net_id);
                        shot1_done = true;
                    }
                    // Shot 2: aim at b's 400-ms-old place while b walks.
                    if !shot2_done && walking && start.elapsed() >= Duration::from_secs(4) {
                        let aim_y = s.pos[1] - 8 * 400;
                        a.send_shot(tick - 8, dir_to([10_000, aim_y, 0]), b.net_id);
                        shot2_done = true;
                    }
                }
                _ => {}
            }
        }
        b.pump();
        std::thread::sleep(PUMP);
    }
    assert!(shot1_done && shot2_done, "a shot never found its aim");
    assert_eq!(hits, 1, "expected exactly one hit (the 150-ms shot)");
    srv.stop();
}

/// Direction from a's eye (0, 0, 900 mm) to `aim`, scaled by 32767 like
/// `VehicleState.rot`.
fn dir_to(aim: [i32; 3]) -> [i16; 3] {
    let dx = aim[0] as f32;
    let dy = aim[1] as f32;
    let len = (dx * dx + dy * dy).sqrt();
    [
        (dx / len * 32767.0).round() as i16,
        (dy / len * 32767.0).round() as i16,
        0,
    ]
}

// the world state and the event rate limits.

#[test]
fn world_state_broadcast() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut states = 0;
    a.collect(1.3, |ev| {
        if let ClientEvent::Reliable(Reliable::WorldState {
            hour,
            minute,
            weather,
        }) = ev
        {
            assert_eq!((hour, minute, weather), (12, 0, 0));
            states += 1;
        }
    });
    assert!(states >= 1, "no world state within 1.3 s");
    srv.stop();
}

#[test]
fn joiner_sees_the_world_state_with_welcome() {
    let srv = spawn(cfg()).unwrap();
    let a = Side::hello(srv.addr, 1, "a");
    assert!(a.saw_world_state, "the joiner never saw the world state");
    srv.stop();
}

#[test]
fn set_world_state_changes_the_broadcast() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    srv.set_world_state(13, 30, 7);
    let mut found = None;
    a.collect(1.3, |ev| {
        if let ClientEvent::Reliable(Reliable::WorldState {
            hour,
            minute,
            weather,
        }) = ev
        {
            found = Some((hour, minute, weather));
        }
    });
    assert_eq!(found, Some((13, 30, 7)));
    srv.stop();
}

/// a bucket change re-sends the world state to the moved
/// player. The 1 s broadcast gives at most one state in 0.5 s, so two
/// admin moves 100 ms apart must produce at least two.
#[test]
fn bucket_change_resends_the_world_state() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    a.collect(0.3, |_| {});
    srv.set_bucket(a.net_id, 3);
    std::thread::sleep(Duration::from_millis(100));
    srv.set_bucket(a.net_id, 4);
    let mut states = 0;
    let mut buckets = 0;
    a.collect(0.5, |ev| match ev {
        ClientEvent::Reliable(Reliable::WorldState { .. }) => states += 1,
        ClientEvent::Reliable(Reliable::SetBucket { .. }) => buckets += 1,
        _ => {}
    });
    assert_eq!(buckets, 2, "both bucket moves reach the player");
    assert!(states >= 2, "only {states} world states after two moves");
    srv.stop();
}

#[test]
fn chat_rate_limit_drops_beyond_five() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    for i in 0..10 {
        a.send_reliable(&Reliable::Chat {
            from: a.net_id,
            text: format!("t{i}"),
        });
    }
    let mut chats = 0;
    a.collect(1.5, |ev| {
        if matches!(ev, ClientEvent::Reliable(Reliable::Chat { .. })) {
            chats += 1;
        }
    });
    assert_eq!(chats, 5, "the chat rate limit relayed {chats}");
    srv.stop();
}

#[test]
fn shot_rate_limit_drops_beyond_ten() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    for _ in 0..20 {
        a.send_reliable(&Reliable::Shot {
            shooter: a.net_id,
            tick_at_view: 0,
            origin: [0, 0, 900],
            dir: [32767, 0, 0],
            weapon: 1,
            claimed: None,
        });
    }
    let mut shots = 0;
    a.collect(1.5, |ev| {
        if matches!(ev, ClientEvent::Reliable(Reliable::Shot { .. })) {
            shots += 1;
        }
    });
    assert_eq!(shots, 10, "the shot rate limit relayed {shots}");
    srv.stop();
}

// health, death, respawn.

#[test]
fn death_and_respawn() {
    let srv = spawn(cfg()).unwrap();
    let mut a = Side::hello(srv.addr, 1, "a");
    let mut b = Side::hello(srv.addr, 2, "b");

    // Phase 1 (0..3 s): b stands at (10 m, 0, 0), a shoots it five
    // times — four hits of 25 end the life, the fifth lands on the
    // fresh health (it never drops below 0, and one Respawn stays the
    // only one). Phase 2: b's `Respawn` lets it teleport far (the one
    // accepted jump); the next far state is corrected (the anchor
    // stays).
    let start = Instant::now();
    let mut next = start;
    let mut a_seq = 0;
    let mut b_seq = 0;
    let mut shots = 0;
    let mut hits_shooter = 0;
    let mut hits_victim = 0;
    let mut respawns = 0;
    let mut teleported = false;
    let mut seen_far = false;
    let mut seen_corrected = false;
    let phase2_at = Duration::from_secs(3);

    while start.elapsed() < Duration::from_secs(10) {
        let t = start.elapsed();
        if t < phase2_at && Instant::now() >= next {
            a_seq += 1;
            a.send_state_at(a_seq, [0, 0, 0], None, Flags(0));
            b_seq += 1;
            b.send_state_at(b_seq, [10_000, 0, 0], None, Flags(0));
            next += TICK;
        }
        for ev in a.pump() {
            match ev {
                ClientEvent::Unreliable(Unreliable::Snapshot { tick, players, .. }) => {
                    if shots < 5
                        && t >= Duration::from_secs(1) + Duration::from_millis(400 * shots as u64)
                    {
                        let aim = players
                            .iter()
                            .find(|s| s.net_id == b.net_id)
                            .map_or([10_000, 0, 0], |s| [s.pos[0], s.pos[1], 0]);
                        a.send_shot(tick - 2, dir_to(aim), b.net_id);
                        shots += 1;
                    }
                    if let Some(s) = players.iter().find(|s| s.net_id == b.net_id) {
                        if teleported && (49_000..=51_000).contains(&s.pos[0]) {
                            seen_far = true;
                        }
                        if seen_far && s.pos[0] < 60_000 {
                            // The 80 m state was corrected: b stays.
                            seen_corrected = true;
                        }
                    }
                }
                ClientEvent::Reliable(Reliable::Hit { victim, .. }) if victim == b.net_id => {
                    hits_shooter += 1;
                }
                _ => {}
            }
        }
        for ev in b.pump() {
            match ev {
                ClientEvent::Reliable(Reliable::Hit { victim, .. }) if victim == b.net_id => {
                    hits_victim += 1;
                }
                ClientEvent::Reliable(Reliable::Respawn { net_id, .. }) if net_id == b.net_id => {
                    respawns += 1;
                    if !teleported {
                        b_seq += 1;
                        b.send_state_at(b_seq, [50_000, 0, 0], None, Flags(0));
                        teleported = true;
                    } else if seen_far && !seen_corrected {
                        b_seq += 1;
                        b.send_state_at(b_seq, [80_000, 0, 0], None, Flags(0));
                    }
                }
                _ => {}
            }
        }
        // The break waits past the 5th shot's firing so the fifth
        // (reliable) Hit reaches both sides before the loop ends.
        if shots == 5
            && teleported
            && seen_far
            && seen_corrected
            && start.elapsed() >= Duration::from_millis(3300)
        {
            break;
        }
        std::thread::sleep(PUMP);
    }
    assert_eq!(shots, 5);
    assert_eq!(respawns, 1, "five hits send exactly one Respawn");
    assert_eq!(hits_shooter, 5, "the shooter sees every hit");
    assert_eq!(hits_victim, 5, "the victim sees every hit");
    assert!(seen_far, "the respawn teleport was not accepted");
    assert!(seen_corrected, "the next far state was not corrected");
    srv.stop();
}

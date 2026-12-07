#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Codec round trips, the 42-byte rule, prefix and fuzz checks.

use mm_protocol::codec::{
    DecodeError, decode_reliable, decode_unreliable, encode_reliable, encode_unreliable,
};
use mm_protocol::msg::*;

fn sample_player(net_id: NetId, seq: u32, vehicle: Option<(NetId, u8)>) -> PlayerState {
    PlayerState {
        net_id,
        seq,
        tick: 1234,
        pos: [1_500_000, -250_000, 7_000],
        heading: 49152,
        vel: [123, -456, 78],
        blend: 200,
        flags: Flags(Flags::AIMING | Flags::CROUCHING),
        model: 0x0a1b2c3d,
        weapon: 42,
        vehicle,
    }
}

fn sample_vehicle(net_id: NetId, seq: u32) -> VehicleState {
    VehicleState {
        net_id,
        seq,
        tick: 999,
        model: 0x11223344,
        pos: [-1_000, 2_000, -3_000],
        rot: [1, -2, 3, -4],
        vel: [10, 20, 30],
        throttle: -100,
        brake: 200,
        steer: -50,
        handbrake: true,
        doors: 0b1010_1010,
        damage: 77,
    }
}

fn all_reliable() -> Vec<Reliable> {
    vec![
        Reliable::Hello {
            protocol: PROTOCOL_VERSION,
            name: "alice".into(),
        },
        Reliable::Welcome {
            net_id: 1,
            tick: 100,
            bucket: 0,
        },
        Reliable::PlayerJoined {
            net_id: 1,
            name: "alice".into(),
            model: 7,
            pos: [1000, -2000, 3000],
            heading: 12345,
        },
        Reliable::PlayerLeft { net_id: 1 },
        Reliable::ServerTime {
            tick: 100,
            sent_at_ms: 123_456_789_011,
        },
        Reliable::Chat {
            from: 1,
            text: "hello world".into(),
        },
        Reliable::SpawnVehicle {
            net_id: 2,
            model: 8,
            pos: [1, 2, 3],
            heading: 9,
            owner: 1,
        },
        Reliable::EnterVehicle {
            player: 1,
            vehicle: 2,
            seat: 0,
        },
        Reliable::ExitVehicle {
            player: 1,
            vehicle: 2,
        },
        Reliable::OwnerChanged {
            vehicle: 2,
            owner: Some(3),
        },
        Reliable::Shot {
            shooter: 1,
            tick_at_view: 500,
            origin: [10, 20, 30],
            dir: [1, 0, -1],
            weapon: 5,
            claimed: Some((2, 3)),
        },
        Reliable::Hit {
            attacker: 1,
            victim: 2,
            weapon: 5,
            bone: 9,
            damage: 25,
        },
        Reliable::Respawn {
            net_id: 1,
            pos: [4, 5, 6],
            heading: 7,
        },
        Reliable::SetBucket {
            net_id: 1,
            bucket: 5,
        },
        Reliable::WorldState {
            hour: 13,
            minute: 45,
            weather: 0,
        },
        Reliable::Correction {
            net_id: 1,
            pos: [8, 9, 10],
            heading: 11,
            hard: false,
        },
    ]
}

fn all_unreliable() -> Vec<Unreliable> {
    vec![
        Unreliable::Player(sample_player(1, 1, None)),
        Unreliable::Player(sample_player(1, 2, Some((2, 0)))),
        Unreliable::Vehicle(sample_vehicle(2, 1)),
        Unreliable::Snapshot {
            tick: 777,
            players: vec![
                sample_player(1, 10, None),
                sample_player(2, 11, Some((3, 1))),
                sample_player(3, 12, None),
            ],
            vehicles: vec![sample_vehicle(3, 5), sample_vehicle(4, 6)],
        },
    ]
}

#[test]
fn every_reliable_round_trips() {
    for m in all_reliable() {
        let mut buf = Vec::new();
        encode_reliable(&m, &mut buf);
        let back = decode_reliable(&buf).unwrap();
        assert_eq!(back, m);
    }
    assert_eq!(all_reliable().len(), 16);
}

#[test]
fn every_unreliable_round_trips() {
    for m in all_unreliable() {
        let mut buf = Vec::new();
        encode_unreliable(&m, &mut buf);
        let back = decode_unreliable(&buf).unwrap();
        assert_eq!(back, m);
    }
}

#[test]
fn player_state_is_42_bytes() {
    let mut buf = Vec::new();
    encode_unreliable(&Unreliable::Player(sample_player(1, 1, None)), &mut buf);
    assert_eq!(buf.len(), 1 + 42);
    // With a vehicle: the option byte plus id and seat.
    let mut buf = Vec::new();
    encode_unreliable(
        &Unreliable::Player(sample_player(1, 1, Some((2, 0)))),
        &mut buf,
    );
    assert_eq!(buf.len(), 1 + 45);
}

#[test]
fn short_input_is_short() {
    let mut inputs: Vec<(Vec<u8>, bool)> = Vec::new(); // (encoding, is_reliable)
    for m in all_reliable() {
        let mut buf = Vec::new();
        encode_reliable(&m, &mut buf);
        inputs.push((buf, true));
    }
    for m in all_unreliable() {
        let mut buf = Vec::new();
        encode_unreliable(&m, &mut buf);
        inputs.push((buf, false));
    }
    for (buf, is_reliable) in inputs {
        for n in 0..buf.len() {
            let res = if is_reliable {
                decode_reliable(&buf[..n]).map(|_| ())
            } else {
                decode_unreliable(&buf[..n]).map(|_| ())
            };
            assert!(
                matches!(res, Err(DecodeError::Short) | Err(DecodeError::Trailing)),
                "prefix of length {n} of {buf:?}: {res:?}"
            );
        }
    }
}

#[test]
fn unknown_kind() {
    assert_eq!(decode_reliable(&[200]), Err(DecodeError::Kind(200)));
    assert_eq!(decode_unreliable(&[200]), Err(DecodeError::Kind(200)));
    assert_eq!(decode_reliable(&[]), Err(DecodeError::Short));
}

#[test]
fn long_chat_refused() {
    let text = "x".repeat(300);
    let mut buf = Vec::new();
    encode_reliable(&Reliable::Chat { from: 1, text }, &mut buf);
    assert_eq!(decode_reliable(&buf), Err(DecodeError::TooLong(256)));
}

#[test]
fn trailing_refused() {
    let mut buf = Vec::new();
    encode_reliable(&Reliable::PlayerLeft { net_id: 1 }, &mut buf);
    buf.push(0);
    assert_eq!(decode_reliable(&buf), Err(DecodeError::Trailing));
}

/// Fixed-seed xorshift64*, no rand crate.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn byte(&mut self) -> u8 {
        (self.next_u64() >> 33) as u8
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

#[test]
fn fuzz_does_not_panic() {
    let mut rng = Rng::new(0x5eed_2026_1206);
    let mut decoded = 0usize;
    for _ in 0..10_000 {
        let len = rng.below(96) as usize;
        let bytes: Vec<u8> = (0..len).map(|_| rng.byte()).collect();
        if decode_reliable(&bytes).is_ok() {
            decoded += 1;
        }
        if decode_unreliable(&bytes).is_ok() {
            decoded += 1;
        }
    }
    // Random bytes rarely form a valid message; a few must, or the fuzzer is
    // not exercising the decoders at all.
    assert!(decoded > 0, "no random input decoded at all");
}

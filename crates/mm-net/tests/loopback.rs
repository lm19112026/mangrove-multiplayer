#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Loopback transport tests and the link simulator tests.

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use mm_net::sim::{LinkProfile, SimProxy};
use mm_net::{ClientEvent, ClientNet, PROTOCOL_ID, ServerEvent, ServerNet};
use mm_protocol::{PlayerState, Reliable, Unreliable};

fn player_state(seq: u32) -> PlayerState {
    PlayerState {
        net_id: 1,
        seq,
        tick: seq,
        pos: [0, 0, 0],
        heading: 0,
        vel: [0, 0, 0],
        blend: 0,
        flags: mm_protocol::Flags(0),
        model: 0,
        weapon: 0,
        vehicle: None,
    }
}

fn loop_ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

#[test]
fn connect_and_exchange() {
    let mut server = ServerNet::bind("127.0.0.1:0".parse().unwrap(), 8, PROTOCOL_ID).unwrap();
    let addr = server.addr();
    let mut client = ClientNet::connect(addr, 42, PROTOCOL_ID).unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut hello_sent = false;
    let mut got_welcome = false;
    while Instant::now() < deadline && !got_welcome {
        for ev in client.update(loop_ms(5)).unwrap() {
            match ev {
                ClientEvent::Connected if !hello_sent => {
                    client.send_reliable(&Reliable::Hello {
                        protocol: mm_protocol::PROTOCOL_VERSION,
                        name: "test".into(),
                    });
                    hello_sent = true;
                }
                ClientEvent::Reliable(Reliable::Welcome { .. }) => got_welcome = true,
                _ => {}
            }
        }
        for ev in server.update(loop_ms(5)).unwrap() {
            if let ServerEvent::Reliable(cid, Reliable::Hello { protocol, .. }) = ev {
                assert_eq!(protocol, mm_protocol::PROTOCOL_VERSION);
                server.send_reliable(
                    cid,
                    &Reliable::Welcome {
                        net_id: 1,
                        tick: 0,
                        bucket: 0,
                    },
                );
            }
        }
        client.flush().unwrap();
        server.flush().unwrap();
        std::thread::sleep(loop_ms(2));
    }
    assert!(hello_sent, "client never connected");
    assert!(got_welcome, "welcome never arrived within 2 s");
}

#[test]
fn unreliable_arrives() {
    let mut server = ServerNet::bind("127.0.0.1:0".parse().unwrap(), 8, PROTOCOL_ID).unwrap();
    let addr = server.addr();
    let mut client = ClientNet::connect(addr, 7, PROTOCOL_ID).unwrap();

    let start = Instant::now();
    let mut connected = false;
    let mut sent = 0u32;
    let mut received = 0usize;
    let mut next_send = start;
    while sent < 100 || (received < 100 && start.elapsed() < Duration::from_secs(6)) {
        if !connected {
            for ev in client.update(loop_ms(5)).unwrap() {
                if matches!(ev, ClientEvent::Connected) {
                    connected = true;
                }
            }
        }
        if connected && sent < 100 && Instant::now() >= next_send {
            client.send_unreliable(&Unreliable::Player(player_state(sent)));
            sent += 1;
            next_send += loop_ms(50);
        }
        for ev in server.update(loop_ms(5)).unwrap() {
            if matches!(ev, ServerEvent::Unreliable(_, Unreliable::Player(_))) {
                received += 1;
            }
        }
        client.flush().unwrap();
        server.flush().unwrap();
        std::thread::sleep(loop_ms(2));
    }
    assert_eq!(sent, 100);
    assert!(
        received >= 95,
        "only {received} of 100 unreliable messages arrived"
    );
}

#[test]
fn sim_drops_and_delays() {
    // Latency 100 ms, no jitter, no loss: each of 20 messages arrives after
    // 100 ± 15 ms.
    let far = UdpSocket::bind("127.0.0.1:0").unwrap();
    let proxy = SimProxy::start(
        "127.0.0.1:0".parse().unwrap(),
        far.local_addr().unwrap(),
        LinkProfile {
            latency_ms: 100,
            jitter_ms: 0,
            loss: 0.0,
        },
    )
    .unwrap();
    let near = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut sent_at = vec![Instant::now(); 20];
    for (i, t) in sent_at.iter_mut().enumerate() {
        *t = Instant::now();
        near.send_to(&(i as u32).to_le_bytes(), proxy.listen())
            .unwrap();
        std::thread::sleep(loop_ms(2));
    }
    far.set_read_timeout(Some(loop_ms(50))).unwrap();
    let mut delays = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while delays.len() < 20 && Instant::now() < deadline {
        let mut buf = [0u8; 16];
        if let Ok((len, _)) = far.recv_from(&mut buf)
            && len >= 4
        {
            let seq = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
            delays.push(Instant::now().duration_since(sent_at[seq]).as_secs_f64() * 1000.0);
        }
    }
    assert_eq!(delays.len(), 20, "not all messages arrived");
    for d in &delays {
        assert!(
            (85.0..115.0).contains(d),
            "one-way delay {d:.1} ms outside 100 ± 15 ms"
        );
    }
    proxy.stop();

    // Loss 0.5: between 30 % and 70 % of 200 messages arrive.
    let far = UdpSocket::bind("127.0.0.1:0").unwrap();
    let proxy = SimProxy::start(
        "127.0.0.1:0".parse().unwrap(),
        far.local_addr().unwrap(),
        LinkProfile {
            latency_ms: 100,
            jitter_ms: 0,
            loss: 0.5,
        },
    )
    .unwrap();
    let near = UdpSocket::bind("127.0.0.1:0").unwrap();
    for i in 0..200u16 {
        near.send_to(&i.to_le_bytes(), proxy.listen()).unwrap();
    }
    far.set_read_timeout(Some(loop_ms(50))).unwrap();
    let mut arrived = 0usize;
    let deadline = Instant::now() + Duration::from_secs(2);
    while arrived < 200 && Instant::now() < deadline {
        let mut buf = [0u8; 16];
        if let Ok((len, _)) = far.recv_from(&mut buf)
            && len >= 2
        {
            arrived += 1;
        }
    }
    let frac = arrived as f32 / 200.0;
    assert!(
        (0.30..=0.70).contains(&frac),
        "arrival fraction {frac:.2} outside 0.30..0.70"
    );
    proxy.stop();
}

/// Drives both sides for up to `secs`; whether the client connected.
fn connects_within(server: &mut ServerNet, client: &mut ClientNet, secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        let _ = client.update(loop_ms(5));
        let _ = server.update(loop_ms(5));
        let _ = client.flush();
        let _ = server.flush();
        if client.is_connected() {
            return true;
        }
        std::thread::sleep(loop_ms(2));
    }
    false
}

/// The live-session bug (7 Dec): a client that starts long after the server
/// must still join. The server has run for 20 minutes; the client's clock
/// is the same epoch clock.
#[test]
fn late_client_joins_a_long_running_server() {
    let start = mm_net::netcode_now();
    let mut server =
        ServerNet::bind_at("127.0.0.1:0".parse().unwrap(), 8, PROTOCOL_ID, start).unwrap();
    server.update(Duration::from_secs(1200)).unwrap();
    let mut client = ClientNet::connect_at(
        server.addr(),
        7,
        PROTOCOL_ID,
        start + Duration::from_secs(1200),
    )
    .unwrap();
    assert!(
        connects_within(&mut server, &mut client, 5),
        "{}",
        client.describe()
    );
}

/// The old behaviour, pinned: a zero-based client clock against a server
/// that has run longer than the token's 300 s is rejected as expired.
#[test]
fn zero_based_client_clock_is_rejected_by_an_old_server() {
    let start = mm_net::netcode_now();
    let mut server =
        ServerNet::bind_at("127.0.0.1:0".parse().unwrap(), 8, PROTOCOL_ID, start).unwrap();
    server.update(Duration::from_secs(1200)).unwrap();
    let mut client = ClientNet::connect_at(server.addr(), 8, PROTOCOL_ID, Duration::ZERO).unwrap();
    assert!(!connects_within(&mut server, &mut client, 1));
}

#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The net thread regression tests: `NetHandle` against a real server must
//! deliver `Connected` (the exports path starved on a colliding client id
//! once; these tests drive the handle directly, without the exports). The
//! second test is the link path: the connection runs through a
//! [`SimProxy`] and must still connect and measure an RTT.

use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;
use mm_client::{In, Out};
use mm_net::sim::LinkProfile;

/// Waits for `Connected`, sends `Hello` (renet measures the RTT from the
/// first acked packet, so the client must send something) and returns the
/// first non-zero RTT in ms. With renet's first-sample rule that value is
/// the raw round trip of the first acked packet, not yet smoothed.
fn connect_and_measure(handle: &mm_client::NetHandle, secs: f64) -> f64 {
    let mut connected = false;
    let mut rtt = 0.0;
    let deadline = Instant::now() + Duration::from_secs_f64(secs);
    while Instant::now() < deadline && rtt == 0.0 {
        match handle.from_net.recv_timeout(Duration::from_millis(50)) {
            Ok(In::Event(mm_net::ClientEvent::Connected)) => {
                connected = true;
                handle
                    .to_net
                    .send(Out::Reliable(mm_protocol::Reliable::Hello {
                        protocol: mm_protocol::PROTOCOL_VERSION,
                        name: "rtt-test".into(),
                    }))
                    .unwrap();
            }
            Ok(In::Rtt(ms)) if ms > 0.0 => rtt = ms,
            _ => {}
        }
    }
    assert!(connected, "the net thread never reported Connected");
    rtt
}

fn server() -> mm_server::RunningServer {
    mm_server::spawn(mm_server::ServerConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        max_clients: 80,
        radius_m: 400.0,
    })
    .unwrap()
}

#[test]
fn net_handle_emits_events() {
    let srv = server();
    let handle = mm_client::debug_net_handle(srv.addr).unwrap();
    let mut seen = 0usize;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match handle.from_net.recv_timeout(Duration::from_millis(50)) {
            Ok(_) => seen += 1,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    handle.stop();
    srv.stop();
    assert!(seen > 0, "the net thread sent nothing");
}

/// with a link profile the client connects through the simulated
/// proxy (loopback, any port) and the RTT reflects the one-way latency.
#[test]
fn net_handle_through_a_simulated_link() {
    let srv = server();
    let handle = mm_client::debug_net_handle_link(
        srv.addr,
        LinkProfile {
            latency_ms: 20,
            jitter_ms: 5,
            loss: 0.0,
        },
    )
    .unwrap();
    let listen = handle.link_listen().expect("a link proxy listens");
    assert!(listen.ip().is_loopback(), "the proxy listens on {listen}");
    let rtt = connect_and_measure(&handle, 5.0);
    handle.stop();
    srv.stop();
    // Each direction carries 20 ms +- 5 ms, so the first acked packet's
    // round trip is at least 2 * (20 - 5) = 30 ms; 250 ms catches a stall.
    assert!(rtt >= 30.0, "the RTT {rtt} ms is below the simulated link");
    assert!(rtt < 250.0, "the RTT {rtt} ms is far above the link");
}

/// The outbound channel type stays nameable for the tests (the re-export
/// is what makes `In`/`Out` visible without the private module).
#[test]
fn out_variant_is_nameable() {
    let msg = Out::Reliable(mm_protocol::Reliable::Hello {
        protocol: 1,
        name: "t".into(),
    });
    assert!(matches!(msg, Out::Reliable(_)));
}

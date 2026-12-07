#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Smoke test: a full `ClientNet` completes the netcode handshake through a
//! [`SimProxy`] with latency, jitter and loss (the path bot B takes).

use std::time::{Duration, Instant};

use mm_net::sim::{LinkProfile, SimProxy};
use mm_net::{ClientEvent, ClientNet, PROTOCOL_ID};

#[test]
fn handshake_through_proxy() {
    let mut server =
        mm_net::ServerNet::bind("127.0.0.1:0".parse().unwrap(), 8, PROTOCOL_ID).unwrap();
    let proxy = SimProxy::start(
        "127.0.0.1:0".parse().unwrap(),
        server.addr(),
        LinkProfile {
            latency_ms: 100,
            jitter_ms: 20,
            loss: 0.02,
        },
    )
    .unwrap();
    let mut net = ClientNet::connect(proxy.listen(), 1, PROTOCOL_ID).unwrap();

    let mut connected = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !connected {
        if let Ok(events) = net.update(Duration::from_millis(5)) {
            connected = events.iter().any(|e| matches!(e, ClientEvent::Connected));
        }
        let _ = server.update(Duration::from_millis(5));
        let _ = net.flush();
        let _ = server.flush();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(connected, "no Connected through the proxy");
    proxy.stop();
}

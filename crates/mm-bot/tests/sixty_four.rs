#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The 64-bot test: the server runs in-process, 64 bots walk circles
//! for 20 s. Every bot must receive at least 18 snapshots per second on
//! average, and the server's measured tick time must stay below 10 ms.

use std::time::Duration;

#[test]
#[ignore = "slow: 64 bots for 20 s"]
fn sixty_four_bots() {
    let srv = mm_server::spawn(mm_server::ServerConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        max_clients: 80,
        radius_m: 400.0,
    })
    .unwrap();

    let cfg = mm_bot::BotConfig {
        server: srv.addr,
        count: 64,
        route: mm_bot::Route::Circle { radius_m: 20.0 },
        profile: None,
        overrides: Vec::new(),
        record_player: false,
    };
    let handle = mm_bot::run_bots(cfg);

    std::thread::sleep(Duration::from_secs(20));

    // Every bot receives >= 18 snapshots per second on average, measured
    // over the time it was connected (the pool connects at startup).
    let mut min_rate = f64::MAX;
    for i in 0..64 {
        let active_s = (20.0 - handle.stats.connected_at_us(i) as f64 / 1e6).max(1.0);
        let rate = handle.stats.snapshots(i) as f64 / active_s;
        min_rate = min_rate.min(rate);
    }
    assert!(
        min_rate >= 18.0,
        "the slowest bot averaged {min_rate:.1} snapshots/s"
    );
    assert_eq!(handle.stats.connected(), 64, "not all bots connected");

    // The server loop's measured tick time stays < 10 ms.
    let (ticks, _last_us, max_us) = srv.stats.snapshot();
    assert!(ticks > 100, "only {ticks} ticks ran");
    assert!(max_us < 10_000, "the server tick peaked at {max_us} us");

    handle.stop();
    srv.stop();
}

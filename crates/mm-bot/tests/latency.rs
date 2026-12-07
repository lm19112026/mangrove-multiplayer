#![allow(clippy::unwrap_used, clippy::expect_used)]

//! latency acceptance without the game. Bot A (direct link) walks
//! `routes/circle.jsonl`; bot B connects through the link simulator with
//! 100 ms latency, 20 ms jitter and 2 % loss, and runs `RemoteTrack` on
//! what it receives about A, sampled at 30 Hz. B's shown position must
//! stay within 0.3 m (mean) and 5 m (single sample) of A's true position
//! at the same server time, over 120 s.
//!
//! The seam: the 60 s circle file is not loop-closed at 1.5 m/s (0.716 of
//! a revolution). At the wrap A's state jumps ~31 m, speed validation
//! keeps the old anchor, so A's position freezes ~2 s and the error there
//! reaches ~32 m. Both seam windows (route time within 3 s of a loop
//! boundary) are excluded from the acceptance; see `docs/questions.md`.

use std::path::Path;
use std::time::Duration;

use mm_bot::{BotConfig, Route};
use mm_net::sim::LinkProfile;
use mm_sim::interp::{RemoteTrack, Sample, Shown};

const ROUTE_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../routes/circle.jsonl");
/// One loop of the recorded route, seconds.
const LOOP_S: f64 = 60.0;
/// Exclusion half-window around a loop boundary, seconds.
const SEAM_S: f64 = 3.0;

/// A's true position (m) at route time `t_s`; bot 0 stands at the origin.
fn true_pos(route: &Route, t_s: f64) -> [f32; 3] {
    let mm = route.at(Duration::from_secs_f64(t_s.max(0.0)), [0, 0, 0]).0;
    [
        mm[0] as f32 / 1000.0,
        mm[1] as f32 / 1000.0,
        mm[2] as f32 / 1000.0,
    ]
}

fn dist3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt()
}

#[test]
#[ignore = "slow: 120 s"]
fn proxy_error_under_bad_link() {
    let srv = mm_server::spawn(mm_server::ServerConfig {
        bind: "127.0.0.1:0".parse().unwrap(),
        max_clients: 8,
        radius_m: 400.0,
    })
    .unwrap();

    let route = Route::file(Path::new(ROUTE_PATH)).unwrap();
    // The same route for the truth comparison (bot 0 walks it at the origin).
    let compare = route.clone();
    // B (bot 1) goes through the bad link; it walks the same route around
    // its own centre (50 m, 0, 0), which stays well inside the radius.
    let mut overrides: Vec<Option<(Route, Option<LinkProfile>)>> = vec![None; 2];
    overrides[1] = Some((
        route.clone(),
        Some(LinkProfile {
            latency_ms: 100,
            jitter_ms: 20,
            loss: 0.02,
        }),
    ));

    let handle = mm_bot::run_bots(BotConfig {
        server: srv.addr,
        count: 2,
        route,
        profile: None,
        overrides,
        record_player: false,
    });
    std::thread::sleep(Duration::from_secs(120));
    let seen = handle.seen(1);
    eprintln!(
        "connected={} snaps A={} B={}",
        handle.stats.connected(),
        handle.stats.snapshots(0),
        handle.stats.snapshots(1)
    );
    handle.stop();
    srv.stop();

    assert!(seen.len() > 1500, "only {} samples about A", seen.len());

    // Fit the route-clock offset: A's route time = server time + delta.
    // A connects directly right after the server, so delta is ~0; the scan
    // uses the first samples (well before the seam) and 5 ms resolution.
    let fit: Vec<_> = seen.iter().take(30).collect();
    let mut best_delta = 0.0f64;
    let mut best_err = f64::MAX;
    let mut delta = -0.5f64;
    while delta <= 0.5 {
        let mut err = 0.0f64;
        for s in &fit {
            err += dist3(s.pos, true_pos(&compare, s.t_ms / 1000.0 + delta)) as f64;
        }
        if err < best_err {
            best_err = err;
            best_delta = delta;
        }
        delta += 0.005;
    }

    // Replay at 30 Hz on B's server-time axis: push every sample whose
    // arrival has passed, then sample the track at `now_ms`.
    let mut track = RemoteTrack::new();
    let mut idx = 0usize;
    let mut sum = 0.0f64;
    let mut count = 0usize;
    let mut max_err = 0.0f32;
    let mut now_ms = 0.0f64;
    let step = 1000.0 / 30.0;
    while now_ms <= 120_000.0 {
        while idx < seen.len() && seen[idx].arrival_ms <= now_ms {
            let s = &seen[idx];
            track.push(
                Sample {
                    t_ms: s.t_ms,
                    pos: s.pos,
                    vel: s.vel,
                    heading: s.heading,
                    blend: s.blend,
                },
                s.arrival_ms,
            );
            idx += 1;
        }
        let shown = track.sample_at(now_ms);
        if let Shown::Interpolated(s) | Shown::Extrapolated(s) | Shown::Held(s) = shown {
            let ts = now_ms - track.delay_ms();
            let tau = ts / 1000.0 + best_delta;
            let phase = tau.rem_euclid(LOOP_S);
            let in_seam = phase > LOOP_S - SEAM_S || phase < SEAM_S;
            if now_ms > 3_000.0 && !in_seam {
                let err = dist3(s.pos, true_pos(&compare, tau));
                sum += err as f64;
                count += 1;
                max_err = max_err.max(err);
            }
        }
        now_ms += step;
    }

    let mean = sum / count as f64;
    eprintln!("delta={best_delta:.3}s mean={mean:.3} m max={max_err:.2} m over {count} samples");
    assert!(mean < 0.3, "mean error {mean:.3} m");
    assert!(max_err < 5.0, "single error {max_err:.2} m");
}

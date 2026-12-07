//! The headless bot binary:
//! `mm-bot --server 127.0.0.1:30120 --count 64 --circle 20` or
//! `--route routes/circle.jsonl`, with an optional link profile
//! (`--latency --jitter --loss`). Prints one line per second.
//! `mm-bot --write-circle routes/circle.jsonl --radius 20 --seconds 60`
//! generates the route file instead.
//! `mm-bot --compare a.jsonl b.jsonl` checks a replay against a recording
//! (0.3 m rule).
//! `mm-bot --record-player routes/player1.jsonl` records what the bots see
//! of bot 0's walk and writes it as a route file; it keeps running
//! until Ctrl-C.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use mm_bot::Route;
use mm_net::sim::LinkProfile;

#[derive(Parser)]
#[command(name = "mm-bot", about = "The Mangrove Multiplayer headless bots")]
struct Args {
    /// The server address.
    #[arg(long, default_value = "127.0.0.1:30120")]
    server: String,
    /// Number of bots.
    #[arg(long, default_value_t = 1)]
    count: usize,
    /// Walk a circle of this radius (metres).
    #[arg(long)]
    circle: Option<f32>,
    /// Replay a recorded route file (JSONL).
    #[arg(long)]
    route: Option<PathBuf>,
    /// One-way latency of the link simulator, ms.
    #[arg(long, default_value_t = 0)]
    latency: u32,
    /// Jitter of the link simulator, ms.
    #[arg(long, default_value_t = 0)]
    jitter: u32,
    /// Drop probability of the link simulator, 0..1.
    #[arg(long, default_value_t = 0.0)]
    loss: f32,
    /// Write a circle route to this file instead of running.
    #[arg(long)]
    write_circle: Option<PathBuf>,
    /// Radius (metres) for `--write-circle`.
    #[arg(long, default_value_t = 20.0)]
    radius: f32,
    /// Length (seconds) for `--write-circle`.
    #[arg(long, default_value_t = 60.0)]
    seconds: f64,
    /// Record what the bots see of bot 0 and write it as this route file
    ///; the run continues until Ctrl-C.
    #[arg(long)]
    record_player: Option<PathBuf>,
    /// compare two route files (`--compare recorded.jsonl replayed.jsonl`):
    /// prints the best time shift, the mean and the maximum position error
    /// and exits 0 when the maximum is within 0.3 m.
    #[arg(long, num_args = 2, value_names = ["A", "B"])]
    compare: Option<Vec<PathBuf>>,
    /// Seconds to run before writing the `--record-player` file (default
    /// 60).
    #[arg(long, default_value_t = 60.0)]
    record_seconds: f64,
    /// Mirror the output to an `mm-console` window at this address (or set
    /// `MM_CONSOLE`). Off by default.
    #[arg(long)]
    console: Option<String>,
}

/// Print a line and mirror it to the console when enabled.
fn say(line: &str) {
    println!("{line}");
    mm_log::emit(mm_log::Level::Info, "mm_bot", line);
}

fn main() {
    let args = Args::parse();
    // The bots have no other subscriber: with a console, tracing goes there.
    if let Some(layer) = mm_log::console_layer(args.console.as_deref(), "bot") {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        tracing_subscriber::registry().with(layer).init();
    }

    if let Some(path) = &args.write_circle {
        match mm_bot::write_circle(path, args.radius, args.seconds) {
            Ok(()) => println!("wrote {} ", path.display()),
            Err(e) => {
                eprintln!("write-circle failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(files) = &args.compare {
        let load = |p: &PathBuf| {
            Route::file(p).unwrap_or_else(|e| {
                eprintln!("bad route {}: {e}", p.display());
                std::process::exit(1);
            })
        };
        let (a, b) = (load(&files[0]), load(&files[1]));
        match mm_bot::compare_routes(&a, &b, 500.0) {
            Some(c) => {
                println!(
                    "shift {:+.0} ms, mean {:.3} m, max {:.3} m over {} samples",
                    c.shift_ms, c.mean_m, c.max_m, c.samples
                );
                std::process::exit(if c.max_m <= 0.3 { 0 } else { 2 });
            }
            None => {
                eprintln!("the routes are too short to compare");
                std::process::exit(1);
            }
        }
    }

    let server: SocketAddr = match args.server.parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("bad --server: {e}");
            std::process::exit(1);
        }
    };
    let route = if let Some(path) = &args.route {
        match Route::file(path) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("bad route: {e}");
                std::process::exit(1);
            }
        }
    } else if let Some(radius) = args.circle {
        Route::Circle { radius_m: radius }
    } else {
        Route::Circle { radius_m: 20.0 }
    };
    let profile = if args.latency > 0 || args.jitter > 0 || args.loss > 0.0 {
        Some(LinkProfile {
            latency_ms: args.latency,
            jitter_ms: args.jitter,
            loss: args.loss,
        })
    } else {
        None
    };

    let cfg = mm_bot::BotConfig {
        server,
        count: args.count,
        route,
        profile,
        overrides: Vec::new(),
        record_player: args.record_player.is_some(),
    };
    let handle = mm_bot::run_bots(cfg);

    // One line per second: bots connected, mean RTT, snapshots per second.
    let mut last_total: u64 = 0;
    let started = std::time::Instant::now();
    let mut recorded = false;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let total: u64 = (0..args.count).map(|i| handle.stats.snapshots(i)).sum();
        let rate = total - last_total;
        last_total = total;
        say(&format!(
            "bots connected: {}, mean rtt: {:.1} ms, snapshots/s: {}",
            handle.stats.connected(),
            handle.stats.mean_rtt_ms(),
            rate
        ));
        if let Some(path) = &args.record_player
            && !recorded
            && started.elapsed().as_secs_f64() >= args.record_seconds
        {
            let seen = handle.player_seen();
            match mm_bot::write_route(path, &seen) {
                Ok(()) => {
                    say(&format!(
                        "recorded {} samples to {}",
                        seen.len(),
                        path.display()
                    ));
                    recorded = true;
                }
                Err(e) => eprintln!("record-player failed: {e}"),
            }
        }
    }
}

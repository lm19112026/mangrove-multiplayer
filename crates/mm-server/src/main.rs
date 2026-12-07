//! The MM server binary: `mm-server --bind 0.0.0.0:30120 --max-clients 64
//! --radius 400`.

use std::net::SocketAddr;

use clap::Parser;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Parser)]
#[command(name = "mm-server", about = "The Mangrove Multiplayer server")]
struct Args {
    /// Socket to bind.
    #[arg(long, default_value = "0.0.0.0:30120")]
    bind: String,
    /// Maximum connected clients.
    #[arg(long, default_value_t = 64)]
    max_clients: usize,
    /// Snapshot radius in metres.
    #[arg(long, default_value_t = 400.0)]
    radius: f32,
    /// Mirror the log to an `mm-console` window at this address (or set
    /// `MM_CONSOLE`). Off by default.
    #[arg(long)]
    console: Option<String>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(mm_log::console_layer(args.console.as_deref(), "server"))
        .init();
    let bind: SocketAddr = args.bind.parse()?;
    let server = mm_server::spawn(mm_server::ServerConfig {
        bind,
        max_clients: args.max_clients,
        radius_m: args.radius,
    })?;
    tracing::info!("listening on {}", server.addr);
    server.wait();
    Ok(())
}

//! Optional log sink for the MM console window (`mm-console`).
//!
//! Every MM part (game client, server, bots) can mirror its log lines to a
//! console over a local TCP socket. The sink never blocks its caller: lines go
//! into a bounded queue (oldest dropped when full) and a background thread
//! connects, reconnects and writes. With no console listening the cost per
//! line is one short mutex lock.
//!
//! Wire format (version [`WIRE_VERSION`]): one JSON object per line (`\n`
//! terminated). The first line is a `hello`, then `log` and `stats` frames.

mod layer;
mod sink;
mod wire;

pub use layer::ConsoleLayer;
pub use sink::{DEFAULT_QUEUE, Sink, SinkStats};
pub use wire::{Frame, Level, StatsFrame, WIRE_VERSION, decode_line, encode_line};

use std::sync::OnceLock;

/// Default console address.
pub const DEFAULT_ADDR: &str = "127.0.0.1:30199";

static GLOBAL: OnceLock<Sink> = OnceLock::new();

/// Resolve the console address from an explicit value or `MM_CONSOLE`.
/// An explicit empty value or `0`/`off` disables; `1`/`on` means the default.
pub fn resolve_addr(explicit: Option<&str>) -> Option<String> {
    let raw = match explicit {
        Some(v) => v.to_string(),
        None => std::env::var("MM_CONSOLE").ok()?,
    };
    match raw.trim() {
        "" | "0" | "off" => None,
        "1" | "on" => Some(DEFAULT_ADDR.to_string()),
        other => Some(other.to_string()),
    }
}

/// Start the process-wide sink (first call wins). Returns whether a sink is
/// now installed.
pub fn init_global(addr: &str, source: &str) -> bool {
    let name = std::env::var("MM_CONSOLE_NAME").unwrap_or_else(|_| source.to_string());
    GLOBAL.get_or_init(|| Sink::start(addr, &name));
    true
}

/// The process-wide sink, if [`init_global`] ran.
pub fn global() -> Option<&'static Sink> {
    GLOBAL.get()
}

/// Resolve the address (explicit or `MM_CONSOLE`), start the global sink and
/// return the tracing layer; `None` when the console is not enabled.
pub fn console_layer(explicit: Option<&str>, source: &str) -> Option<ConsoleLayer> {
    let addr = resolve_addr(explicit)?;
    init_global(&addr, source);
    Some(ConsoleLayer::global())
}

/// Mirror one line to the global sink (no-op when disabled).
pub fn emit(level: Level, target: &str, msg: &str) {
    if let Some(s) = GLOBAL.get() {
        s.log(level, target, msg);
    }
}

/// Mirror a stats frame to the global sink (no-op when disabled).
pub fn emit_stats(mut stats: StatsFrame) {
    if let Some(s) = GLOBAL.get() {
        if stats.t == 0 {
            stats.t = sink::now_ms();
        }
        s.send(Frame::Stats(stats));
    }
}

/// Install a tracing subscriber that only mirrors to the console (used by the
/// client DLL, which has no other subscriber). Returns false if one exists.
pub fn install_tracing_only() -> bool {
    use tracing_subscriber::layer::SubscriberExt;
    if GLOBAL.get().is_none() {
        return false;
    }
    let sub = tracing_subscriber::registry().with(ConsoleLayer::global());
    tracing::subscriber::set_global_default(sub).is_ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn resolve_addr_forms() {
        assert_eq!(resolve_addr(Some("")), None);
        assert_eq!(resolve_addr(Some("off")), None);
        assert_eq!(resolve_addr(Some("1")).as_deref(), Some(DEFAULT_ADDR));
        assert_eq!(
            resolve_addr(Some("10.0.0.2:5000")).as_deref(),
            Some("10.0.0.2:5000")
        );
    }
}

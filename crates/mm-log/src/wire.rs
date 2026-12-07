//! Versioned wire frames: one JSON object per line.

use serde::{Deserialize, Serialize};

/// Wire protocol version, sent in every `hello`.
pub const WIRE_VERSION: u32 = 1;

/// Log level, ordered by severity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Trace => "TRACE",
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

impl From<&tracing::Level> for Level {
    fn from(l: &tracing::Level) -> Self {
        match *l {
            tracing::Level::TRACE => Level::Trace,
            tracing::Level::DEBUG => Level::Debug,
            tracing::Level::INFO => Level::Info,
            tracing::Level::WARN => Level::Warn,
            tracing::Level::ERROR => Level::Error,
        }
    }
}

/// Per-client status numbers (the `MM_STATS` data).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatsFrame {
    pub t: u64,
    pub rtt_ms: f32,
    pub jitter_ms: f32,
    pub loss: f32,
    pub clock_offset_ms: f32,
    pub players: u32,
    pub snaps: u64,
}

/// One frame on the wire.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "lowercase")]
pub enum Frame {
    /// First frame of a connection: protocol version and source name.
    Hello {
        v: u32,
        source: String,
    },
    /// One log line. `t` is milliseconds since the Unix epoch.
    Log {
        t: u64,
        level: Level,
        target: String,
        msg: String,
    },
    Stats(StatsFrame),
}

/// Encode a frame as one line including the trailing newline.
pub fn encode_line(frame: &Frame) -> String {
    let mut s = serde_json::to_string(frame).unwrap_or_default();
    s.push('\n');
    s
}

/// Decode one line. Unknown or malformed lines are an error (callers skip).
pub fn decode_line(line: &str) -> Result<Frame, serde_json::Error> {
    serde_json::from_str(line.trim_end())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_all_frames() {
        let frames = [
            Frame::Hello {
                v: WIRE_VERSION,
                source: "client:alice".into(),
            },
            Frame::Log {
                t: 1_700_000_000_123,
                level: Level::Warn,
                target: "mm_client".into(),
                msg: "line with \"quotes\"\nand newline, unicode: äöü".into(),
            },
            Frame::Stats(StatsFrame {
                t: 5,
                rtt_ms: 12.5,
                jitter_ms: 1.25,
                loss: 0.5,
                clock_offset_ms: -3.0,
                players: 4,
                snaps: 99,
            }),
        ];
        for f in frames {
            let line = encode_line(&f);
            assert!(line.ends_with('\n'));
            assert_eq!(line.matches('\n').count(), 1, "one line per frame");
            assert_eq!(decode_line(&line).unwrap(), f);
        }
    }

    #[test]
    fn malformed_is_error() {
        assert!(decode_line("not json").is_err());
        assert!(decode_line("{\"k\":\"nope\"}").is_err());
    }

    #[test]
    fn levels_order() {
        assert!(Level::Error > Level::Warn && Level::Warn > Level::Info);
        assert!(Level::Debug > Level::Trace);
    }
}

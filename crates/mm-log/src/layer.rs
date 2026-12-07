//! A tracing layer that mirrors events to the sink.

use std::fmt::Write;

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

use crate::sink::Sink;
use crate::wire::Level;

/// Layer forwarding every event to a [`Sink`].
pub struct ConsoleLayer {
    sink: Option<Sink>,
}

impl ConsoleLayer {
    pub fn new(sink: Sink) -> Self {
        Self { sink: Some(sink) }
    }

    /// Use the process-wide sink (inert when none was initialised).
    pub fn global() -> Self {
        Self {
            sink: crate::global().cloned(),
        }
    }
}

#[derive(Default)]
struct Fields {
    msg: String,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.msg, "{value:?}");
        } else {
            if !self.msg.is_empty() {
                self.msg.push(' ');
            }
            let _ = write!(self.msg, "{}={value:?}", field.name());
        }
    }
}

impl<S: Subscriber> Layer<S> for ConsoleLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let Some(sink) = &self.sink else { return };
        let mut f = Fields::default();
        event.record(&mut f);
        let meta = event.metadata();
        sink.log(Level::from(meta.level()), meta.target(), &f.msg);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::wire::Frame;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn events_become_frames() {
        let sink = Sink::detached(16);
        let sub = tracing_subscriber::registry().with(ConsoleLayer::new(sink.clone()));
        tracing::subscriber::with_default(sub, || {
            tracing::warn!(peer = 3, "client timed out");
            tracing::info!(target: "mm_net", "hello");
        });
        let got = sink.drain();
        assert_eq!(got.len(), 2);
        assert!(
            matches!(&got[0], Frame::Log { level: Level::Warn, msg, .. } if msg == "client timed out peer=3")
        );
        assert!(
            matches!(&got[1], Frame::Log { target, msg, .. } if target == "mm_net" && msg == "hello")
        );
    }
}

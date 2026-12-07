//! Listener: accepts sources (clients, server, bots), one reader thread each.

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::Sender;

use mm_log::{Frame, WIRE_VERSION, decode_line};

/// What the UI thread receives.
#[derive(Debug)]
pub enum Event {
    Frame {
        source: String,
        frame: Frame,
    },
    Disconnected {
        source: String,
    },
    /// A source spoke a different wire version.
    BadVersion {
        source: String,
        v: u32,
    },
}

/// Bind and accept in a background thread. `notify` is called after every
/// event (used to request a repaint). Returns the bound address.
pub fn listen(
    addr: &str,
    tx: Sender<Event>,
    notify: impl Fn() + Send + Clone + 'static,
) -> std::io::Result<SocketAddr> {
    let l = TcpListener::bind(addr)?;
    let local = l.local_addr()?;
    std::thread::Builder::new()
        .name("mm-console-accept".into())
        .spawn(move || {
            for conn in l.incoming().flatten() {
                let tx = tx.clone();
                let notify = notify.clone();
                let _ = std::thread::Builder::new()
                    .name("mm-console-conn".into())
                    .spawn(move || read_conn(conn, &tx, &notify));
            }
        })?;
    Ok(local)
}

fn read_conn(conn: TcpStream, tx: &Sender<Event>, notify: &impl Fn()) {
    let peer = conn.peer_addr().map(|a| a.to_string()).unwrap_or_default();
    let mut source = format!("unknown@{peer}");
    for line in BufReader::new(conn).lines() {
        let Ok(line) = line else { break };
        let Ok(frame) = decode_line(&line) else {
            continue; // skip malformed lines, keep the connection
        };
        if let Frame::Hello { v, source: s } = &frame {
            if *v != WIRE_VERSION {
                let _ = tx.send(Event::BadVersion {
                    source: s.clone(),
                    v: *v,
                });
                notify();
                return;
            }
            source = s.clone();
        }
        if tx
            .send(Event::Frame {
                source: source.clone(),
                frame,
            })
            .is_err()
        {
            return;
        }
        notify();
    }
    let _ = tx.send(Event::Disconnected { source });
    notify();
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use mm_log::{Level, Sink};
    use std::sync::mpsc::channel;
    use std::time::Duration;

    #[test]
    fn receives_from_sink_and_sees_restart() {
        let (tx, rx) = channel();
        let addr = listen("127.0.0.1:0", tx, || {}).unwrap().to_string();
        let sink = Sink::start(&addr, "bot 1");
        sink.log(Level::Info, "mm_bot", "hi");
        let mut saw_hello = false;
        let mut saw_log = false;
        while !(saw_hello && saw_log) {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                Event::Frame {
                    source,
                    frame: Frame::Hello { .. },
                } => {
                    assert_eq!(source, "bot 1");
                    saw_hello = true;
                }
                Event::Frame {
                    source,
                    frame: Frame::Log { msg, .. },
                } => {
                    assert_eq!((source.as_str(), msg.as_str()), ("bot 1", "hi"));
                    saw_log = true;
                }
                _ => {}
            }
        }
        sink.shutdown();
    }

    #[test]
    fn wrong_version_rejected_and_garbage_skipped() {
        use std::io::Write;
        let (tx, rx) = channel();
        let addr = listen("127.0.0.1:0", tx, || {}).unwrap();
        let mut c = TcpStream::connect(addr).unwrap();
        c.write_all(b"garbage\n{\"k\":\"hello\",\"v\":999,\"source\":\"x\"}\n")
            .unwrap();
        match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            Event::BadVersion { source, v } => assert_eq!((source.as_str(), v), ("x", 999)),
            e => panic!("unexpected {e:?}"),
        }
    }
}

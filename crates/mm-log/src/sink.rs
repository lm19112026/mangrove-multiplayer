//! Non-blocking sink: bounded drop-oldest queue plus a connecting thread.

use std::collections::VecDeque;
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::wire::{Frame, Level, WIRE_VERSION, encode_line};

/// Default queue capacity in frames.
pub const DEFAULT_QUEUE: usize = 4096;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const RETRY_DELAY: Duration = Duration::from_millis(1000);

/// Counters for tests and diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkStats {
    pub queued: usize,
    pub dropped: u64,
    pub sent: u64,
    pub connected: bool,
}

struct Shared {
    queue: Mutex<VecDeque<Frame>>,
    cv: Condvar,
    cap: usize,
    dropped: AtomicU64,
    sent: AtomicU64,
    connected: AtomicBool,
    stop: AtomicBool,
}

/// Handle to the sink. Cloneable; the worker stops when the last handle that
/// called [`Sink::shutdown`] does so (or never, for the process-wide sink).
#[derive(Clone)]
pub struct Sink {
    shared: Arc<Shared>,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Sink {
    /// Start a sink towards `addr` (host:port) announcing `source`.
    pub fn start(addr: &str, source: &str) -> Sink {
        Self::start_with_capacity(addr, source, DEFAULT_QUEUE)
    }

    pub fn start_with_capacity(addr: &str, source: &str, cap: usize) -> Sink {
        let sink = Self::detached(cap);
        let shared = sink.shared.clone();
        let addr = addr.to_string();
        let source = source.to_string();
        // A failed spawn only means no console output; never fail the caller.
        let _ = std::thread::Builder::new()
            .name("mm-log".into())
            .spawn(move || worker(&shared, &addr, &source));
        sink
    }

    /// A sink with no worker (queue only); used by tests.
    pub fn detached(cap: usize) -> Sink {
        Sink {
            shared: Arc::new(Shared {
                queue: Mutex::new(VecDeque::new()),
                cv: Condvar::new(),
                cap: cap.max(1),
                dropped: AtomicU64::new(0),
                sent: AtomicU64::new(0),
                connected: AtomicBool::new(false),
                stop: AtomicBool::new(false),
            }),
        }
    }

    /// Queue a frame. Never blocks on the network; drops the oldest frame
    /// when full.
    pub fn send(&self, frame: Frame) {
        let Ok(mut q) = self.shared.queue.lock() else {
            return;
        };
        if q.len() >= self.shared.cap {
            q.pop_front();
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
        q.push_back(frame);
        drop(q);
        self.shared.cv.notify_one();
    }

    pub fn log(&self, level: Level, target: &str, msg: &str) {
        self.send(Frame::Log {
            t: now_ms(),
            level,
            target: target.to_string(),
            msg: msg.to_string(),
        });
    }

    /// Take everything queued (tests, and the worker).
    pub fn drain(&self) -> Vec<Frame> {
        match self.shared.queue.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn stats(&self) -> SinkStats {
        SinkStats {
            queued: self.shared.queue.lock().map(|q| q.len()).unwrap_or(0),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
            sent: self.shared.sent.load(Ordering::Relaxed),
            connected: self.shared.connected.load(Ordering::Relaxed),
        }
    }

    /// Ask the worker to exit.
    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.cv.notify_all();
    }
}

fn connect(addr: &str) -> Option<TcpStream> {
    let target = addr.to_socket_addrs().ok()?.next()?;
    let s = TcpStream::connect_timeout(&target, CONNECT_TIMEOUT).ok()?;
    let _ = s.set_nodelay(true);
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    Some(s)
}

fn worker(sh: &Shared, addr: &str, source: &str) {
    while !sh.stop.load(Ordering::Relaxed) {
        let Some(mut stream) = connect(addr) else {
            // Console absent: wait, keeping the queue bounded by drop-oldest.
            wait(sh, RETRY_DELAY);
            continue;
        };
        let hello = encode_line(&Frame::Hello {
            v: WIRE_VERSION,
            source: source.to_string(),
        });
        if stream.write_all(hello.as_bytes()).is_err() {
            wait(sh, RETRY_DELAY);
            continue;
        }
        sh.connected.store(true, Ordering::Relaxed);
        'conn: while !sh.stop.load(Ordering::Relaxed) {
            let batch: Vec<Frame> = {
                let Ok(mut q) = sh.queue.lock() else {
                    return;
                };
                if q.is_empty() {
                    match sh.cv.wait_timeout(q, Duration::from_millis(500)) {
                        Ok((g, _)) => q = g,
                        Err(_) => return,
                    }
                }
                q.drain(..).collect()
            };
            if batch.is_empty() {
                continue;
            }
            let mut text = String::new();
            for f in &batch {
                text.push_str(&encode_line(f));
            }
            if stream.write_all(text.as_bytes()).is_err() {
                break 'conn; // batch lost; reconnect
            }
            sh.sent.fetch_add(batch.len() as u64, Ordering::Relaxed);
        }
        sh.connected.store(false, Ordering::Relaxed);
    }
}

fn wait(sh: &Shared, d: Duration) {
    // Sleep in small steps so shutdown is prompt.
    let end = std::time::Instant::now() + d;
    while std::time::Instant::now() < end && !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::wire::decode_line;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    #[test]
    fn drop_oldest_when_full() {
        let s = Sink::detached(3);
        for i in 0..5 {
            s.log(Level::Info, "t", &format!("m{i}"));
        }
        let st = s.stats();
        assert_eq!((st.queued, st.dropped), (3, 2));
        let msgs: Vec<String> = s
            .drain()
            .into_iter()
            .filter_map(|f| match f {
                Frame::Log { msg, .. } => Some(msg),
                _ => None,
            })
            .collect();
        assert_eq!(msgs, ["m2", "m3", "m4"]);
    }

    #[test]
    fn delivers_to_listener_with_hello_and_reconnects() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let s = Sink::start(&addr, "server");
        s.log(Level::Info, "a", "first");
        let (c, _) = l.accept().unwrap();
        let mut r = BufReader::new(c);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(
            matches!(decode_line(&line).unwrap(), Frame::Hello { v, source } if v == WIRE_VERSION && source == "server")
        );
        line.clear();
        r.read_line(&mut line).unwrap();
        assert!(matches!(decode_line(&line).unwrap(), Frame::Log { msg, .. } if msg == "first"));
        // Console restarts: drop the connection, accept again.
        drop(r);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut got = false;
        l.set_nonblocking(true).unwrap();
        while std::time::Instant::now() < deadline && !got {
            s.log(Level::Info, "a", "again");
            if let Ok((c, _)) = l.accept() {
                c.set_nonblocking(false).unwrap();
                let mut r = BufReader::new(c);
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                got = matches!(decode_line(&line), Ok(Frame::Hello { .. }));
            } else {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        s.shutdown();
        assert!(got, "sink reconnected after the console restarted");
    }
}

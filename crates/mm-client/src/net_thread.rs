//! The net thread: one thread owns the [`ClientNet`]. The tick talks
//! to it over two bounded(256) crossbeam channels: `to_net` carries outbound
//! messages, `from_net` carries inbound events and the RTT. The thread loops
//! every 10 ms: `update`, forward events, send the queued messages, `flush`.
//!
//! with a link profile (`link=` arg) a [`SimProxy`] sits between the
//! client and the server — the client connects to the proxy, the proxy
//! relays with the profile's delay, jitter and loss (the acceptance run's
//! 100 ms / 20 ms / 2 %). Without a profile the client connects directly.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded};
use mm_net::sim::{LinkProfile, SimProxy};
use mm_net::{ClientEvent, ClientNet, PROTOCOL_ID};
use mm_protocol::{Reliable, Unreliable};

/// One outbound message.
#[derive(Debug)]
pub enum Out {
    Reliable(Reliable),
    Unreliable(Unreliable),
}

/// What the tick receives from the net thread.
#[derive(Debug)]
pub enum In {
    /// A transport event.
    Event(ClientEvent),
    /// The smoothed RTT in ms, sent on every loop.
    Rtt(f64),
    /// Loss and throughput, sent about once a second (`MM_STATS`).
    Net(mm_net::NetInfo),
    /// A diagnostic line for the log (transport errors, a stuck handshake).
    Diag(String),
}

/// One loop of the net thread.
const LOOP: Duration = Duration::from_millis(10);
/// `In::Net` goes out every this many loops (about a second).
const INFO_EVERY_LOOPS: u64 = 100;
/// A stuck handshake is reported every this many loops (5 s).
const STUCK_EVERY_LOOPS: u64 = 500;
/// Channel depth; the tick drains every frame, so this only cushions hiccups.
const DEPTH: usize = 256;
/// The link simulator's bind address: loopback, any free port —
/// the design keeps ports out of the code.
const PROXY_BIND: &str = "127.0.0.1:0";

/// The handles the tick holds; [`NetHandle::stop`] joins the thread.
pub struct NetHandle {
    pub to_net: Sender<Out>,
    pub from_net: Receiver<In>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    /// The link simulator in front of the connection; kept alive for
    /// the handle's lifetime and stopped after the thread.
    proxy: Option<SimProxy>,
}

impl NetHandle {
    /// Connects to `server` and starts the net thread. With `link`, a
    /// [`SimProxy`] runs between the client and the server.
    pub fn start(
        server: SocketAddr,
        client_id: u64,
        link: Option<LinkProfile>,
    ) -> Result<Self, mm_net::NetError> {
        let (proxy, target) = match link {
            Some(profile) => {
                let listen: SocketAddr = PROXY_BIND.parse().map_err(|e| {
                    mm_net::NetError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
                })?;
                let proxy = SimProxy::start(listen, server, profile)?;
                let target = proxy.listen();
                (Some(proxy), target)
            }
            None => (None, server),
        };
        let net = ClientNet::connect(target, client_id, PROTOCOL_ID)?;
        let (to_tx, to_rx) = bounded::<Out>(DEPTH);
        let (from_tx, from_rx) = bounded::<In>(DEPTH);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let join = std::thread::Builder::new()
            .name("mm-net".into())
            .spawn(move || run(net, to_rx, from_tx, thread_stop))?;
        Ok(Self {
            to_net: to_tx,
            from_net: from_rx,
            stop,
            join: Some(join),
            proxy,
        })
    }

    /// The address the link simulator listens on; `None` when the
    /// client connects directly.
    pub fn link_listen(&self) -> Option<SocketAddr> {
        self.proxy.as_ref().map(SimProxy::listen)
    }

    /// Stops the loop and joins the thread (then the proxy).
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        if let Some(proxy) = self.proxy.take() {
            proxy.stop();
        }
    }
}

fn run(mut net: ClientNet, to_net: Receiver<Out>, from_net: Sender<In>, stop: Arc<AtomicBool>) {
    let mut next = Instant::now() + LOOP;
    let mut last = Instant::now();
    let mut loops = 0u64;
    let mut last_err: Option<String> = None;
    let started = Instant::now();
    let mut connected_once = false;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now < next {
            std::thread::sleep(next - now);
        }
        next += LOOP;
        if next < Instant::now() {
            // A loop overran its slot: resync to the next boundary.
            next = Instant::now() + LOOP;
        }
        let dt = now - last;
        last = now;

        match net.update(dt) {
            Ok(events) => {
                for ev in events {
                    // The tick drains every frame; a full channel means it
                    // stalled for seconds. Drop rather than block the loop.
                    let _ = from_net.try_send(In::Event(ev));
                }
            }
            Err(e) => {
                // Logged on change only (a dead transport errors every loop).
                let text = e.to_string();
                if last_err.as_deref() != Some(text.as_str()) {
                    let _ = from_net.try_send(In::Diag(format!("net error: {text}")));
                    last_err = Some(text);
                }
            }
        }
        while let Ok(out) = to_net.try_recv() {
            match out {
                Out::Reliable(m) => net.send_reliable(&m),
                Out::Unreliable(m) => net.send_unreliable(&m),
            }
        }
        let _ = net.flush();
        let _ = from_net.try_send(In::Rtt(net.rtt_ms()));
        loops += 1;
        connected_once |= net.is_connected();
        // A handshake that does not complete says so (the server may
        // silently drop the request, e.g. an expired token).
        if !connected_once && loops.is_multiple_of(STUCK_EVERY_LOOPS) {
            let _ = from_net.try_send(In::Diag(format!(
                "handshake not complete after {:.0} s: {}",
                started.elapsed().as_secs_f32(),
                net.describe()
            )));
        }
        if loops.is_multiple_of(INFO_EVERY_LOOPS) {
            let _ = from_net.try_send(In::Net(net.net_info()));
        }
    }
}

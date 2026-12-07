//! The link simulator: a UDP proxy that delays and drops datagrams.
//!
//! renet's transport takes a plain `UdpSocket`, so the simulator is a relay
//! the client connects through: `SimProxy::start(listen, forward_to, profile)`
//! binds `listen`, relays datagrams to/from `forward_to` and applies the
//! profile's latency, jitter and loss in both directions. Deterministic:
//! fixed-seed xorshift, no clock reads in the RNG.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::NetError;

/// A network profile: one-way latency, jitter and loss.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkProfile {
    /// Base one-way latency in milliseconds.
    pub latency_ms: u32,
    /// Uniform jitter in milliseconds, added to and subtracted from the latency.
    pub jitter_ms: u32,
    /// Drop probability per datagram, 0.0..=1.0.
    pub loss: f32,
}

/// Fixed-seed xorshift64*.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// A uniform value in [0, 1).
    fn unit_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u32 << 24) as f32
    }
}

impl LinkProfile {
    /// The delay for one datagram: latency ± uniform jitter, never negative.
    fn delay(&self, rng: &mut Rng) -> Duration {
        let jitter = if self.jitter_ms == 0 {
            0.0
        } else {
            (rng.unit_f32() * 2.0 - 1.0) * self.jitter_ms as f32
        };
        let ms = (self.latency_ms as f32 + jitter).max(0.0);
        Duration::from_secs_f64(f64::from(ms) / 1000.0)
    }

    /// Whether this datagram is dropped.
    fn drops(&self, rng: &mut Rng) -> bool {
        self.loss > 0.0 && rng.unit_f32() < self.loss
    }
}

/// One datagram waiting for its delay to expire.
struct Pending {
    ready_at: Instant,
    data: Vec<u8>,
    dst: SocketAddr,
}

/// A running link simulator. [`SimProxy::stop`] joins its thread.
pub struct SimProxy {
    listen: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SimProxy {
    /// Starts the proxy: datagrams from anywhere except `forward_to` are
    /// relayed to `forward_to`, datagrams from `forward_to` back to the last
    /// seen sender. Both directions get the profile's delay and loss.
    pub fn start(
        listen: SocketAddr,
        forward_to: SocketAddr,
        profile: LinkProfile,
    ) -> Result<Self, NetError> {
        let socket = UdpSocket::bind(listen)?;
        let listen = socket.local_addr()?;
        socket.set_read_timeout(Some(Duration::from_millis(5)))?;
        let stop = Arc::new(AtomicBool::new(true));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || run(socket, forward_to, profile, thread_stop));
        Ok(Self {
            listen,
            stop,
            handle: Some(handle),
        })
    }

    /// The address clients connect to.
    pub fn listen(&self) -> SocketAddr {
        self.listen
    }

    /// Stops the proxy and joins its thread.
    pub fn stop(mut self) {
        self.stop.store(false, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run(socket: UdpSocket, forward_to: SocketAddr, profile: LinkProfile, stop: Arc<AtomicBool>) {
    let mut rng = Rng::new(0x51de_0003_0000_0001);
    let mut pending: VecDeque<Pending> = VecDeque::new();
    let mut client: Option<SocketAddr> = None;
    let mut buf = [0u8; 2048];
    loop {
        let now = Instant::now();
        pending.retain(|p| {
            if p.ready_at <= now {
                let _ = socket.send_to(&p.data, p.dst);
                false
            } else {
                true
            }
        });
        match socket.recv_from(&mut buf) {
            Ok((len, src)) => {
                let data = buf[..len].to_vec();
                let dst = if src == forward_to {
                    client
                } else {
                    client = Some(src);
                    Some(forward_to)
                };
                if let Some(dst) = dst
                    && !profile.drops(&mut rng)
                {
                    pending.push_back(Pending {
                        ready_at: now + profile.delay(&mut rng),
                        data,
                        dst,
                    });
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                if !stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

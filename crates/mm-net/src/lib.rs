//! Transport over UDP (renet + netcode) and the link simulator.
//!
//! Channels: 0 = reliable ordered (`Reliable`), 1 = unreliable (`Unreliable`).
//! v1 uses netcode's **unsecure** authentication: LAN and private servers,
//! no certificate or token exchange. A received message that fails to decode
//! is logged with `tracing::warn!` and dropped; it never ends the connection.

pub mod sim;

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mm_protocol::{Reliable, Unreliable, decode_reliable, decode_unreliable};
use renet::ServerEvent as RenetServerEvent;
use renet::{ChannelConfig, ConnectionConfig, RenetClient, RenetServer, SendType};
use renet_netcode::{
    ClientAuthentication, NetcodeClientTransport, NetcodeError, NetcodeServerTransport,
    NetcodeTransportError, ServerAuthentication, ServerConfig,
};

/// Channel 0: reliable ordered messages.
pub const CH_RELIABLE: u8 = 0;
/// Channel 1: unreliable messages and snapshots.
pub const CH_UNRELIABLE: u8 = 1;

/// "MM" v1.
pub const PROTOCOL_ID: u64 = 0x4d4d_0001;

/// Per-channel memory budget. Reliable channels disconnect when full,
/// unreliable channels drop new messages.
const CHANNEL_MEMORY_BYTES: usize = 1 << 20;
/// Reliable resend time.
const RESEND_TIME: Duration = Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("netcode: {0}")]
    Netcode(#[from] NetcodeError),
    #[error("transport: {0}")]
    Transport(#[from] NetcodeTransportError),
}

fn connection_config() -> ConnectionConfig {
    let channels = || {
        vec![
            ChannelConfig {
                channel_id: CH_RELIABLE,
                max_memory_usage_bytes: CHANNEL_MEMORY_BYTES,
                send_type: SendType::ReliableOrdered {
                    resend_time: RESEND_TIME,
                },
            },
            ChannelConfig {
                channel_id: CH_UNRELIABLE,
                max_memory_usage_bytes: CHANNEL_MEMORY_BYTES,
                send_type: SendType::Unreliable,
            },
        ]
    };
    ConnectionConfig {
        // 64 clients x ~3 KB snapshots must fit in one tick, or netcode's
        // pacing throttles the snapshot rate below 20 Hz.
        available_bytes_per_tick: 512_000,
        server_channels_config: channels(),
        client_channels_config: channels(),
    }
}

/// Events the server tick produces.
#[derive(Debug)]
pub enum ServerEvent {
    Connected(u64),
    Disconnected(u64),
    Reliable(u64, Reliable),
    Unreliable(u64, Unreliable),
}

/// Netcode's clock: time since the Unix epoch. Both sides must use the same
/// epoch because the connect token carries an absolute expiry (300 s after
/// the client's start). With a zero-based clock on each side, a client that
/// starts more than 300 s after the server is rejected with "connection
/// expired" (found in the first live session, 7 Dec).
pub fn netcode_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
}

/// The server side of the transport.
pub struct ServerNet {
    server: RenetServer,
    transport: NetcodeServerTransport,
    addr: SocketAddr,
}

impl ServerNet {
    /// Binds the UDP socket. Port 0 picks any free port; read it with
    /// [`ServerNet::addr`].
    pub fn bind(addr: SocketAddr, max_clients: usize, protocol_id: u64) -> Result<Self, NetError> {
        Self::bind_at(addr, max_clients, protocol_id, netcode_now())
    }

    /// Like [`ServerNet::bind`] with an explicit start time (tests).
    pub fn bind_at(
        addr: SocketAddr,
        max_clients: usize,
        protocol_id: u64,
        start: Duration,
    ) -> Result<Self, NetError> {
        let socket = UdpSocket::bind(addr)?;
        let bound = socket.local_addr()?;
        let server = RenetServer::new(connection_config());
        let config = ServerConfig {
            current_time: start,
            max_clients,
            protocol_id,
            public_addresses: vec![bound],
            authentication: ServerAuthentication::Unsecure,
        };
        let transport = NetcodeServerTransport::new(config, socket)?;
        Ok(Self {
            server,
            transport,
            addr: bound,
        })
    }

    /// The bound address (useful when binding port 0).
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Call once per server tick with the time since the last call.
    pub fn update(&mut self, dt: Duration) -> Result<Vec<ServerEvent>, NetError> {
        self.transport.update(dt, &mut self.server)?;
        self.server.update(dt);
        let mut events = Vec::new();
        while let Some(event) = self.server.get_event() {
            match event {
                RenetServerEvent::ClientConnected { client_id } => {
                    events.push(ServerEvent::Connected(client_id));
                }
                RenetServerEvent::ClientDisconnected { client_id, .. } => {
                    events.push(ServerEvent::Disconnected(client_id));
                }
            }
        }
        for client_id in self.server.clients_id() {
            while let Some(bytes) = self.server.receive_message(client_id, CH_RELIABLE) {
                match decode_reliable(&bytes) {
                    Ok(m) => events.push(ServerEvent::Reliable(client_id, m)),
                    Err(e) => tracing::warn!(client = client_id, error = %e,
                        "undecodable reliable message, dropped"),
                }
            }
            while let Some(bytes) = self.server.receive_message(client_id, CH_UNRELIABLE) {
                match decode_unreliable(&bytes) {
                    Ok(m) => events.push(ServerEvent::Unreliable(client_id, m)),
                    Err(e) => tracing::warn!(client = client_id, error = %e,
                        "undecodable unreliable message, dropped"),
                }
            }
        }
        Ok(events)
    }

    /// Queues a reliable message for one client.
    pub fn send_reliable(&mut self, client: u64, m: &Reliable) {
        let mut buf = Vec::new();
        mm_protocol::encode_reliable(m, &mut buf);
        self.server.send_message(client, CH_RELIABLE, buf);
    }

    /// Queues an unreliable message for one client.
    pub fn send_unreliable(&mut self, client: u64, m: &Unreliable) {
        let mut buf = Vec::new();
        mm_protocol::encode_unreliable(m, &mut buf);
        self.server.send_message(client, CH_UNRELIABLE, buf);
    }

    /// The smoothed round-trip time in milliseconds, if the client is connected.
    pub fn rtt_ms(&self, client: u64) -> Option<f64> {
        if self.server.is_connected(client) {
            Some(self.server.rtt(client) * 1000.0)
        } else {
            None
        }
    }

    /// Disconnects one client (server-side kick).
    pub fn disconnect(&mut self, client: u64) {
        self.server.disconnect(client);
    }

    /// Sends everything queued since the last flush.
    pub fn flush(&mut self) -> Result<(), NetError> {
        self.transport.send_packets(&mut self.server);
        Ok(())
    }
}

/// Events the client tick produces.
#[derive(Debug)]
pub enum ClientEvent {
    Connected,
    Disconnected,
    Reliable(Reliable),
    Unreliable(Unreliable),
}

/// What renet measures about the link (the `MM_STATS` overlay).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NetInfo {
    /// Packet loss, 0.0..=1.0.
    pub loss: f64,
    /// Bytes sent per second.
    pub sent_bps: f64,
    /// Bytes received per second.
    pub recv_bps: f64,
}

/// The client side of the transport.
pub struct ClientNet {
    client: RenetClient,
    transport: NetcodeClientTransport,
    reported_connected: bool,
    reported_disconnected: bool,
}

impl ClientNet {
    /// Connects to `server` as `client_id`. The socket binds to any free port.
    pub fn connect(server: SocketAddr, client_id: u64, protocol_id: u64) -> Result<Self, NetError> {
        Self::connect_at(server, client_id, protocol_id, netcode_now())
    }

    /// Like [`ClientNet::connect`] with an explicit start time (tests).
    pub fn connect_at(
        server: SocketAddr,
        client_id: u64,
        protocol_id: u64,
        start: Duration,
    ) -> Result<Self, NetError> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        let client = RenetClient::new(connection_config());
        let authentication = ClientAuthentication::Unsecure {
            protocol_id,
            client_id,
            server_addr: server,
            user_data: None,
        };
        let transport = NetcodeClientTransport::new(start, authentication, socket)?;
        Ok(Self {
            client,
            transport,
            reported_connected: false,
            reported_disconnected: false,
        })
    }

    /// Call once per client tick with the time since the last call.
    pub fn update(&mut self, dt: Duration) -> Result<Vec<ClientEvent>, NetError> {
        let mut events = Vec::new();
        if let Err(e) = self.transport.update(dt, &mut self.client) {
            if is_disconnect(&e) && self.client.is_disconnected() {
                // A disconnected transport errors on every update; report once.
                if !self.reported_disconnected {
                    self.reported_disconnected = true;
                    events.push(ClientEvent::Disconnected);
                }
            } else {
                return Err(e.into());
            }
        }
        self.client.update(dt);
        if self.client.is_connected() && !self.reported_connected {
            self.reported_connected = true;
            events.push(ClientEvent::Connected);
        }
        while let Some(bytes) = self.client.receive_message(CH_RELIABLE) {
            match decode_reliable(&bytes) {
                Ok(m) => events.push(ClientEvent::Reliable(m)),
                Err(e) => tracing::warn!(error = %e, "undecodable reliable message, dropped"),
            }
        }
        while let Some(bytes) = self.client.receive_message(CH_UNRELIABLE) {
            match decode_unreliable(&bytes) {
                Ok(m) => events.push(ClientEvent::Unreliable(m)),
                Err(e) => tracing::warn!(error = %e, "undecodable unreliable message, dropped"),
            }
        }
        Ok(events)
    }

    /// Whether the netcode handshake completed.
    pub fn is_connected(&self) -> bool {
        self.client.is_connected()
    }

    /// A one-line description of the connection state, for logs.
    pub fn describe(&self) -> String {
        format!(
            "connecting={} connected={} disconnected={} reason={:?} since_last_packet={:.1}s",
            self.client.is_connecting(),
            self.client.is_connected(),
            self.client.is_disconnected(),
            self.transport.disconnect_reason(),
            self.transport
                .time_since_last_received_packet()
                .as_secs_f32()
        )
    }

    /// Queues a reliable message.
    pub fn send_reliable(&mut self, m: &Reliable) {
        let mut buf = Vec::new();
        mm_protocol::encode_reliable(m, &mut buf);
        self.client.send_message(CH_RELIABLE, buf);
    }

    /// Queues an unreliable message.
    pub fn send_unreliable(&mut self, m: &Unreliable) {
        let mut buf = Vec::new();
        mm_protocol::encode_unreliable(m, &mut buf);
        self.client.send_message(CH_UNRELIABLE, buf);
    }

    /// The smoothed round-trip time in milliseconds.
    pub fn rtt_ms(&self) -> f64 {
        self.client.rtt() * 1000.0
    }

    /// Packet loss and throughput as renet measures them (`MM_STATS`).
    pub fn net_info(&self) -> NetInfo {
        let i = self.client.network_info();
        NetInfo {
            loss: i.packet_loss,
            sent_bps: i.bytes_sent_per_second,
            recv_bps: i.bytes_received_per_second,
        }
    }

    /// Sends everything queued since the last flush.
    pub fn flush(&mut self) -> Result<(), NetError> {
        self.transport.send_packets(&mut self.client)?;
        Ok(())
    }
}

fn is_disconnect(e: &NetcodeTransportError) -> bool {
    matches!(
        e,
        NetcodeTransportError::Netcode(NetcodeError::Disconnected(_))
            | NetcodeTransportError::Renet(_)
    )
}

use anyhow::{bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use lanbridge_shared::{decode, encode, Wire, MAX_DATAGRAM};
use rand::{rngs::OsRng, Rng};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::{
    net::{TcpStream, UdpSocket},
    time::timeout,
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{protocol::WebSocketConfig, Message},
    MaybeTlsStream, WebSocketStream,
};

const STUN_HOST: &str = "stun.cloudflare.com:3478";
const STUN_COOKIE: [u8; 4] = 0x2112_a442_u32.to_be_bytes();

pub enum Address {
    Udp(String),
    WebSocket(reqwest::Url),
}

impl Address {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.contains("://") {
            let url = reqwest::Url::parse(input).context("read relay WebSocket URL")?;
            let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1"));
            ensure!(
                (url.scheme() == "wss" || (local && url.scheme() == "ws"))
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none(),
                "Enter a wss:// relay URL (ws:// is available for local testing)"
            );
            return Ok(Self::WebSocket(url));
        }
        let (host, port) = input
            .split_once(':')
            .context("Enter a wss:// relay URL or host:port")?;
        ensure!(
            !host.is_empty()
                && !host.contains(char::is_whitespace)
                && port.parse::<u16>().is_ok_and(|p| p != 0),
            "Enter a relay as host:port"
        );
        Ok(Self::Udp(input.into()))
    }
}

pub enum Relay {
    Udp(SocketAddrV4),
    WebSocket(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
}

pub struct Connected {
    pub relay: Relay,
    pub udp: UdpSocket,
    pub local: SocketAddrV4,
    pub public: Option<SocketAddrV4>,
}

impl Relay {
    pub async fn connect(address: Address) -> Result<Connected> {
        let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .await
            .context("bind game UDP socket")?;
        let (relay, route, public) = match address {
            Address::Udp(host) => {
                let address = lookup_v4(&host)
                    .await
                    .context("resolve UDP relay IPv4 address")?;
                ensure!(
                    address.ip().octets()[..3] != [10, 88, 0],
                    "relay must be outside the virtual subnet"
                );
                (Self::Udp(address), address, None)
            }
            Address::WebSocket(url) => {
                let config = WebSocketConfig::default()
                    .max_message_size(Some(MAX_DATAGRAM))
                    .max_frame_size(Some(MAX_DATAGRAM))
                    .write_buffer_size(0)
                    .max_write_buffer_size(MAX_DATAGRAM * 8);
                let connect = timeout(
                    Duration::from_secs(8),
                    connect_async_with_config(url.as_str(), Some(config), true),
                );
                let discovery = async {
                    if matches!(url.host_str(), Some("localhost" | "127.0.0.1")) {
                        return (Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1)), None);
                    }
                    let route = lookup_v4(STUN_HOST).await.ok();
                    let public = match route {
                        Some(route) => discover(&udp, route).await,
                        None => None,
                    };
                    (route, public)
                };
                let (socket, (route, public)) = tokio::join!(connect, discovery);
                let (socket, _) = socket
                    .context("relay WebSocket connection timed out")?
                    .context("connect to relay WebSocket")?;
                let route =
                    route.unwrap_or_else(|| SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 3478));
                (Self::WebSocket(Box::new(socket)), route, public)
            }
        };
        let probe = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        let local_ip = match probe.connect(route).await {
            Ok(()) => match probe.local_addr()? {
                SocketAddr::V4(address) => *address.ip(),
                SocketAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
            },
            Err(error) => {
                if matches!(relay, Self::Udp(_)) {
                    return Err(error).context("find the UDP relay route");
                }
                Ipv4Addr::UNSPECIFIED
            }
        };
        let local = SocketAddrV4::new(local_ip, udp.local_addr()?.port());
        Ok(Connected {
            relay,
            udp,
            local,
            public,
        })
    }

    pub async fn send(&mut self, udp: &UdpSocket, wire: Wire) -> Result<()> {
        let bytes = encode(&wire)?;
        match self {
            Self::Udp(address) => {
                udp.send_to(&bytes, *address)
                    .await
                    .context("send to UDP relay")?;
            }
            Self::WebSocket(socket) => {
                timeout(
                    Duration::from_secs(2),
                    socket.send(Message::Binary(bytes.into())),
                )
                .await
                .context("relay WebSocket send timed out")?
                .context("send to relay WebSocket")?;
            }
        }
        Ok(())
    }

    pub async fn recv(
        &mut self,
        udp: &UdpSocket,
        buffer: &mut [u8],
    ) -> Result<(Wire, Option<SocketAddrV4>)> {
        loop {
            let input = match self {
                Self::Udp(_) => Input::Udp(recv_udp(udp, buffer).await?),
                Self::WebSocket(socket) => tokio::select! {
                    received = recv_udp(udp, buffer) => Input::Udp(received?),
                    received = socket.next() => Input::Web(received.context("relay WebSocket closed")?.context("read relay WebSocket")?),
                },
            };
            let (bytes, source) = match &input {
                Input::Udp((size, SocketAddr::V4(address))) => {
                    let from_relay = matches!(self, Self::Udp(relay) if relay == address);
                    (&buffer[..*size], (!from_relay).then_some(*address))
                }
                Input::Web(Message::Binary(bytes)) => (bytes.as_ref(), None),
                Input::Web(Message::Close(_)) => bail!("relay WebSocket closed"),
                _ => continue,
            };
            if let Ok(wire) = decode(bytes) {
                return Ok((wire, source));
            }
        }
    }
}

enum Input {
    Udp((usize, SocketAddr)),
    Web(Message),
}

async fn lookup_v4(host: &str) -> Result<SocketAddrV4> {
    timeout(Duration::from_secs(3), tokio::net::lookup_host(host))
        .await??
        .find_map(|address| match address {
            SocketAddr::V4(address) => Some(address),
            SocketAddr::V6(_) => None,
        })
        .context("no IPv4 address found")
}

async fn recv_udp(socket: &UdpSocket, buf: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
    loop {
        match socket.recv_from(buf).await {
            // Winsock may report an ICMP response to an earlier punch probe.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                continue
            }
            result => return result,
        }
    }
}

async fn discover(socket: &UdpSocket, server: SocketAddrV4) -> Option<SocketAddrV4> {
    let transaction: [u8; 12] = OsRng.gen();
    let mut request = [0; 20];
    request[..2].copy_from_slice(&1u16.to_be_bytes());
    request[4..8].copy_from_slice(&STUN_COOKIE);
    request[8..].copy_from_slice(&transaction);
    let mut response = [0; 2048];
    for wait in [350, 700, 1000] {
        socket.send_to(&request, server).await.ok()?;
        if let Ok(result) = timeout(Duration::from_millis(wait), async {
            loop {
                let (size, from) = recv_udp(socket, &mut response).await.ok()?;
                if from == SocketAddr::V4(server) {
                    if let Some(address) = mapped_address(&response[..size], transaction) {
                        return Some(address);
                    }
                }
            }
        })
        .await
        {
            return result;
        }
    }
    None
}

fn mapped_address(response: &[u8], transaction: [u8; 12]) -> Option<SocketAddrV4> {
    let header = response.get(..20)?;
    if header[..2] != [0x01, 0x01] || header[4..8] != STUN_COOKIE || header[8..] != transaction {
        return None;
    }
    let body_len = u16::from_be_bytes([header[2], header[3]]) as usize;
    let mut body = response.get(20..20 + body_len)?;
    while let Some(attribute) = body.get(..4) {
        let kind = u16::from_be_bytes([attribute[0], attribute[1]]);
        let len = u16::from_be_bytes([attribute[2], attribute[3]]) as usize;
        let value = body.get(4..4 + len)?;
        if kind == 0x0020 && len == 8 && value[1] == 1 {
            let port = u16::from_be_bytes([value[2], value[3]]) ^ 0x2112;
            let ip: [u8; 4] = std::array::from_fn(|i| value[4 + i] ^ STUN_COOKIE[i]);
            return (port != 0).then(|| SocketAddrV4::new(ip.into(), port));
        }
        body = body.get(4 + len.next_multiple_of(4)..)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stun_mapping_requires_matching_transaction() {
        let transaction = [42; 12];
        let mut response = vec![1, 1, 0, 12];
        response.extend(STUN_COOKIE);
        response.extend(transaction);
        response.extend([0, 0x20, 0, 8, 0, 1, 0x54, 0x22, 0xea, 0x12, 0xd5, 0x45]);
        assert_eq!(
            mapped_address(&response, transaction),
            Some("203.0.113.7:30000".parse().unwrap())
        );
        assert_eq!(mapped_address(&response, [0; 12]), None);
    }
}

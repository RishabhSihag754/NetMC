use lanbridge_shared::MTU;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

pub const MINECRAFT: Ipv4Addr = Ipv4Addr::new(224, 0, 2, 60);
const SUBNET_BROADCAST: Ipv4Addr = Ipv4Addr::new(10, 88, 0, 255);
const MINECRAFT_PORT: u16 = 4445;
const GAME_PORTS: &[u16] = &[
    2302, 2303, 27015, 27016, 27031, 27036, 28960, 3074, 19132, 25565, 4445,
];

pub struct Ipv4 {
    pub source: Ipv4Addr,
    pub destination: Ipv4Addr,
    pub discovery: bool,
}

impl Ipv4 {
    pub fn parse(packet: &[u8]) -> Option<Self> {
        let fixed = packet.get(..20)?;
        let header = usize::from(fixed[0] & 0x0f) * 4;
        let length = usize::from(u16::from_be_bytes([fixed[2], fixed[3]]));
        if fixed[0] >> 4 != 4
            || header < 20
            || length < header
            || length != packet.len()
            || length > MTU
        {
            return None;
        }
        let source = Ipv4Addr::new(fixed[12], fixed[13], fixed[14], fixed[15]);
        let destination = Ipv4Addr::new(fixed[16], fixed[17], fixed[18], fixed[19]);
        let udp = packet.get(header..header + 8);
        let unfragmented = u16::from_be_bytes([fixed[6], fixed[7]]) & 0x3fff == 0;
        let discovery = fixed[9] == 17
            && unfragmented
            && udp.is_some_and(|udp| {
                let port = u16::from_be_bytes([udp[2], udp[3]]);
                let udp_length = usize::from(u16::from_be_bytes([udp[4], udp[5]]));
                udp_length == length - header
                    && match destination {
                        MINECRAFT => port == MINECRAFT_PORT,
                        SUBNET_BROADCAST | Ipv4Addr::BROADCAST => GAME_PORTS.contains(&port),
                        _ => false,
                    }
            });
        Some(Self {
            source,
            destination,
            discovery,
        })
    }
}

// Games can explicitly select the physical adapter for multicast. Listen on
// that interface as well and forward only announcements sent by this computer.
pub struct Listener {
    socket: UdpSocket,
    physical: Ipv4Addr,
    virtual_ip: Ipv4Addr,
    last_tun_announcement: Option<(Instant, Vec<u8>)>,
}

impl Listener {
    pub fn bind(physical: Ipv4Addr, virtual_ip: Ipv4Addr) -> io::Result<Self> {
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        socket.set_reuse_address(true)?;
        #[cfg(unix)]
        socket.set_reuse_port(true)?;
        socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MINECRAFT_PORT).into())?;
        socket.join_multicast_v4(&MINECRAFT, &physical)?;
        // Keep a group membership on the tunnel so its inbound multicast is
        // accepted by the IPv4 stack even before a game binds to the adapter.
        let _ = socket.join_multicast_v4(&MINECRAFT, &virtual_ip);
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket: UdpSocket::from_std(socket.into())?,
            physical,
            virtual_ip,
            last_tun_announcement: None,
        })
    }

    pub async fn recv(&self, buffer: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        self.socket.recv_from(buffer).await
    }

    pub fn observe_tun(&mut self, packet: &[u8]) {
        // Keep an exact payload copy only to suppress a near-simultaneous
        // duplicate of the same Minecraft announcement from another adapter.
        if packet.get(16..20) == Some(MINECRAFT.octets().as_slice()) {
            let header = usize::from(packet[0] & 0x0f) * 4;
            self.last_tun_announcement = Some((Instant::now(), packet[header + 8..].to_vec()));
        }
    }

    pub fn announcement(&self, source: SocketAddr, payload: &[u8]) -> Option<Vec<u8>> {
        let SocketAddr::V4(source) = source else {
            return None;
        };
        if *source.ip() != self.physical || payload.len() > MTU - 28 || payload.is_empty() {
            return None;
        }
        if self
            .last_tun_announcement
            .as_ref()
            .is_some_and(|(when, bytes)| {
                when.elapsed() < Duration::from_millis(150) && bytes == payload
            })
        {
            return None;
        }
        Some(announcement_packet(self.virtual_ip, source.port(), payload))
    }
}

fn announcement_packet(source: Ipv4Addr, port: u16, payload: &[u8]) -> Vec<u8> {
    let length = (28 + payload.len()) as u16;
    let mut packet = vec![0; usize::from(length)];
    packet[0] = 0x45;
    packet[2..4].copy_from_slice(&length.to_be_bytes());
    packet[8] = 1;
    packet[9] = 17;
    packet[12..16].copy_from_slice(&source.octets());
    packet[16..20].copy_from_slice(&MINECRAFT.octets());
    let sum: u32 = packet[..20]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|word| u32::from(u16::from_be_bytes(*word)))
        .sum();
    let sum = (sum & 0xffff) + (sum >> 16);
    let sum = (sum & 0xffff) + (sum >> 16);
    packet[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    packet[20..22].copy_from_slice(&port.to_be_bytes());
    packet[22..24].copy_from_slice(&MINECRAFT_PORT.to_be_bytes());
    packet[24..26].copy_from_slice(&(length - 20).to_be_bytes());
    // UDP checksum zero is valid for IPv4. Preserve the sender's game port.
    packet[28..].copy_from_slice(payload);
    packet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minecraft_announcement_preserves_source_and_destination() {
        let source = Ipv4Addr::new(10, 88, 0, 2);
        let mut packet =
            announcement_packet(source, 53001, b"[MOTD]LanBridge[/MOTD][AD]53000[/AD]");
        let ip = Ipv4::parse(&packet).unwrap();
        assert!(ip.discovery);
        assert_eq!(ip.source, source);
        assert_eq!(ip.destination, MINECRAFT);
        assert_eq!(&packet[20..22], &53001u16.to_be_bytes());
        packet[22..24].copy_from_slice(&5353u16.to_be_bytes());
        assert!(!Ipv4::parse(&packet).unwrap().discovery);
    }
}

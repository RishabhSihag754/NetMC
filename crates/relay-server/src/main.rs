use anyhow::{bail, Context, Result};
use lanbridge_shared::{
    decode, encode,
    relay::{Endpoint, Outbox, Relay},
    KeyPair, Wire, MAX_DATAGRAM, PORT,
};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr},
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

async fn flush(socket: &UdpSocket, outbox: &mut Outbox) {
    for (address, wire) in outbox.drain(..) {
        let Endpoint::Udp(address) = address else {
            continue;
        };
        if let Ok(bytes) = encode(&wire) {
            if let Err(error) = socket.send_to(&bytes, address).await {
                eprintln!("UDP send to {address} failed: {error}");
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--generate-key") {
        let keys = KeyPair::generate();
        println!(
            "Private key (keep secret): {}",
            hex::encode(keys.secret_bytes())
        );
        println!(
            "Public key (share with players): {}",
            hex::encode(keys.public())
        );
        return Ok(());
    }
    let secret = std::env::var("LANBRIDGE_RELAY_SECRET")
        .context("set LANBRIDGE_RELAY_SECRET or run lanbridge-relay --generate-key")?;
    let mut bytes = [0; 32];
    hex::decode_to_slice(secret, &mut bytes).context("relay secret must be 64 hex characters")?;
    if bytes == [0; 32] {
        bail!("generate a random relay secret");
    }
    let keys = KeyPair::from_bytes(bytes);
    let bind = std::env::var("LANBRIDGE_BIND").unwrap_or_else(|_| format!("0.0.0.0:{PORT}"));
    let socket = UdpSocket::bind(bind)
        .await
        .context("bind relay UDP socket")?;
    println!(
        "LanBridge relay listening on {} · public key {}",
        socket.local_addr()?,
        hex::encode(keys.public())
    );

    tokio::select! {
        result = serve(socket, keys) => result,
        result = tokio::signal::ctrl_c() => result.context("listen for shutdown signal"),
    }
}

async fn serve(socket: UdpSocket, keys: KeyPair) -> Result<()> {
    let mut relay = Relay::default();
    let started = Instant::now();
    let mut sweep = tokio::time::interval(Duration::from_secs(1));
    let mut pending_by_ip = HashMap::<Ipv4Addr, u32>::new();
    let mut new_attempts = 0;
    let mut input = [0; MAX_DATAGRAM + 1];
    let mut outbox = Vec::new();
    loop {
        tokio::select! {
            _ = sweep.tick() => {
                pending_by_ip.clear();
                new_attempts = 0;
                relay.expire(started.elapsed().as_millis() as u64, &mut outbox);
            }
            datagram = socket.recv_from(&mut input) => {
                let (size, source) = datagram.context("read relay UDP socket")?;
                let SocketAddr::V4(address) = source else { continue };
                let Ok(wire @ Wire::Up { from, .. }) = decode(&input[..size]) else { continue };
                if !relay.contains(&from) {
                    if new_attempts >= 256 {
                        continue;
                    }
                    new_attempts += 1;
                    let count = pending_by_ip.entry(*address.ip()).or_default();
                    if *count >= 24 {
                        continue;
                    }
                    *count += 1;
                }
                relay.receive(&keys, Endpoint::Udp(address), wire, started.elapsed().as_millis() as u64, &mut outbox);
            }
        }
        flush(&socket, &mut outbox).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanbridge_shared::{
        Channel, Client, Identity, PeerInfo, PeerMessage, RoomCode, RoomIntent, Server, CONTROL,
        PEER,
    };
    use tokio::time::timeout;

    struct ClientSocket {
        udp: UdpSocket,
        keys: KeyPair,
        control: Channel,
    }

    impl ClientSocket {
        async fn new(relay: SocketAddr, key: Identity) -> Self {
            let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            udp.connect(relay).await.unwrap();
            let keys = KeyPair::generate();
            let control = keys.channel(key, CONTROL).unwrap();
            Self { udp, keys, control }
        }

        async fn send(&mut self, message: Client) {
            let packet = self.control.seal(&message).unwrap();
            let wire = Wire::Up {
                from: self.keys.public(),
                packet,
            };
            self.udp.send(&encode(&wire).unwrap()).await.unwrap();
        }

        async fn response(&mut self) -> Wire {
            let mut input = [0; MAX_DATAGRAM];
            let size = timeout(Duration::from_secs(2), self.udp.recv(&mut input))
                .await
                .unwrap()
                .unwrap();
            decode(&input[..size]).unwrap()
        }

        async fn control_response(&mut self) -> Server {
            let Wire::Down(packet) = self.response().await else {
                panic!("expected control message")
            };
            self.control.open(packet).unwrap()
        }

        async fn enter(&mut self, room: RoomIntent, name: &str) -> (RoomCode, Vec<PeerInfo>) {
            self.send(Client::Hello).await;
            let Server::Challenge(challenge) = self.control_response().await else {
                panic!("expected challenge")
            };
            let SocketAddr::V4(local) = self.udp.local_addr().unwrap() else {
                panic!("expected IPv4")
            };
            self.send(Client::Enter {
                challenge,
                room,
                name: name.into(),
                local,
            })
            .await;
            let Server::Room { code, members, .. } = self.control_response().await else {
                panic!("expected room")
            };
            (code, members)
        }
    }

    #[tokio::test]
    async fn real_udp_room_relay_and_leave() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let keys = KeyPair::generate();
        let public = keys.public();
        let task = tokio::spawn(serve(server, keys));
        let mut host = ClientSocket::new(address, public).await;
        let mut guest = ClientSocket::new(address, public).await;
        let mut outsider = ClientSocket::new(address, public).await;

        let (room, members) = host.enter(RoomIntent::Create, "Host").await;
        assert_eq!(members[0].slot, 1);
        assert_eq!(
            SocketAddr::V4(members[0].public),
            host.udp.local_addr().unwrap()
        );
        let (_, members) = guest.enter(RoomIntent::Join(room), "Guest").await;
        assert_eq!(
            members.iter().map(|member| member.slot).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(
            matches!(host.control_response().await, Server::Room { members, .. } if members.len() == 2)
        );
        outsider.enter(RoomIntent::Create, "Other Room").await;

        let mut h2g = host.keys.channel(guest.keys.public(), PEER).unwrap();
        let mut g2h = guest.keys.channel(host.keys.public(), PEER).unwrap();
        let packet = h2g.seal(&PeerMessage::Ping(24)).unwrap();
        host.send(Client::Relay {
            to: guest.keys.public(),
            packet,
        })
        .await;
        let Wire::Peer { from, packet } = guest.response().await else {
            panic!("expected relayed peer packet")
        };
        assert_eq!(from, host.keys.public());
        assert!(matches!(
            g2h.open::<PeerMessage>(packet).unwrap(),
            PeerMessage::Ping(24)
        ));

        let packet = outsider
            .keys
            .channel(guest.keys.public(), PEER)
            .unwrap()
            .seal(&PeerMessage::Ping(99))
            .unwrap();
        outsider
            .send(Client::Relay {
                to: guest.keys.public(),
                packet,
            })
            .await;
        let mut input = [0; MAX_DATAGRAM];
        assert!(
            timeout(Duration::from_millis(150), guest.udp.recv(&mut input))
                .await
                .is_err()
        );

        guest.send(Client::Leave).await;
        assert!(
            matches!(host.control_response().await, Server::Room { members, .. } if members.len() == 1 && members[0].slot == 1)
        );
        task.abort();
    }
}

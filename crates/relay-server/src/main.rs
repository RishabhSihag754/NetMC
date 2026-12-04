use anyhow::{bail, Context, Result};
use lanbridge_shared::{
    decode, encode, Challenge, Channel, Client, Identity, KeyPair, PeerInfo, RoomCode, RoomIntent,
    Server, Wire, CONTROL, MAX_DATAGRAM, MAX_PLAYERS, PORT,
};
use rand::{rngs::OsRng, Rng};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

const MEMBER_TTL: Duration = Duration::from_secs(15);
const PENDING_TTL: Duration = Duration::from_secs(8);
const MAX_SESSIONS: usize = 4096;

struct Session {
    channel: Channel,
    challenge: Challenge,
    address: SocketAddrV4,
    last_seen: Instant,
    membership: Option<(RoomCode, PeerInfo)>,
    rejected: Option<String>,
}

#[derive(Default)]
struct Relay {
    sessions: HashMap<Identity, Session>,
    rooms: HashMap<RoomCode, Vec<Identity>>,
    revision: u64,
}

type Outbox = Vec<(SocketAddrV4, Wire)>;

impl Relay {
    fn control(&mut self, id: Identity, message: &Server, out: &mut Outbox) {
        if let Some(session) = self.sessions.get_mut(&id) {
            if let Ok(packet) = session.channel.seal(message) {
                out.push((session.address, Wire::Down(packet)));
            }
        }
    }

    fn snapshot(&mut self, code: RoomCode, recipient: Option<Identity>, out: &mut Outbox) {
        let Some(ids) = self.rooms.get(&code) else {
            return;
        };
        let members = ids
            .iter()
            .filter_map(|id| {
                self.sessions
                    .get(id)?
                    .membership
                    .as_ref()
                    .map(|(_, peer)| peer.clone())
            })
            .collect();
        let message = Server::Room {
            code,
            revision: self.revision,
            members,
        };
        let recipients = recipient.map_or_else(|| ids.clone(), |id| vec![id]);
        for id in recipients {
            self.control(id, &message, out);
        }
    }

    fn remove(&mut self, id: Identity, out: &mut Outbox) {
        let Some((code, _)) = self.sessions.remove(&id).and_then(|s| s.membership) else {
            return;
        };
        if let Some(ids) = self.rooms.get_mut(&code) {
            ids.retain(|member| *member != id);
            if ids.is_empty() {
                self.rooms.remove(&code);
            }
        }
        self.revision += 1;
        self.snapshot(code, None, out);
    }

    fn expire(&mut self, now: Instant, out: &mut Outbox) {
        let expired: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|(id, session)| {
                let ttl = if session.membership.is_some() {
                    MEMBER_TTL
                } else {
                    PENDING_TTL
                };
                (now.duration_since(session.last_seen) >= ttl).then_some(*id)
            })
            .collect();
        for id in expired {
            self.remove(id, out);
        }
    }

    fn reject(&mut self, id: Identity, reason: &str, out: &mut Outbox) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.rejected = Some(reason.into());
        }
        self.control(id, &Server::Rejected(reason.into()), out);
    }

    fn enter(
        &mut self,
        id: Identity,
        intent: RoomIntent,
        name: String,
        local: SocketAddrV4,
        out: &mut Outbox,
    ) {
        let code = match intent {
            RoomIntent::Create => loop {
                let candidate = RoomCode::random();
                if !self.rooms.contains_key(&candidate) {
                    break candidate;
                }
            },
            RoomIntent::Join(code) if code.valid() && self.rooms.contains_key(&code) => code,
            RoomIntent::Join(_) => {
                self.control(id, &Server::Rejected("Room code was not found".into()), out);
                return;
            }
        };

        let mut used = [false; MAX_PLAYERS as usize + 1];
        for member in self.rooms.get(&code).into_iter().flatten() {
            if let Some((_, peer)) = &self.sessions[member].membership {
                used[peer.slot as usize] = true;
            }
        }
        let first_slot = if matches!(intent, RoomIntent::Create) {
            1
        } else {
            2
        };
        let Some(slot) = (first_slot..=MAX_PLAYERS).find(|slot| !used[*slot as usize]) else {
            self.reject(id, "This room already has seven guests", out);
            return;
        };
        let name = name.trim();
        if name.is_empty() || name.len() > 32 || name.chars().any(char::is_control) {
            self.reject(id, "Enter a player name of 1–32 bytes", out);
            return;
        }
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let public = session.address;
        let local = if local.port() != 0 && (local.ip().is_private() || local.ip().is_link_local())
        {
            local
        } else {
            public
        };
        session.membership = Some((
            code,
            PeerInfo {
                id,
                name: name.into(),
                slot,
                public,
                local,
            },
        ));
        self.rooms.entry(code).or_default().push(id);
        self.revision += 1;
        self.snapshot(code, None, out);
    }

    fn receive(
        &mut self,
        keys: &KeyPair,
        from: Identity,
        address: SocketAddrV4,
        packet: lanbridge_shared::Sealed,
        now: Instant,
        out: &mut Outbox,
    ) {
        if !self.sessions.contains_key(&from) {
            if self.sessions.len() >= MAX_SESSIONS {
                return;
            }
            let Ok(mut channel) = keys.channel(from, CONTROL) else {
                return;
            };
            // A join must echo a fresh challenge from the relay. A captured Hello
            // cannot create room membership or revive a previous session.
            if !matches!(channel.open::<Client>(packet), Ok(Client::Hello)) {
                return;
            }
            let challenge = OsRng.gen();
            self.sessions.insert(
                from,
                Session {
                    channel,
                    challenge,
                    address,
                    last_seen: now,
                    membership: None,
                    rejected: None,
                },
            );
            self.control(from, &Server::Challenge(challenge), out);
            return;
        }

        let Some(session) = self.sessions.get_mut(&from) else {
            return;
        };
        let Ok(message) = session.channel.open::<Client>(packet) else {
            return;
        };
        let membership = session.membership.as_ref().map(|(code, _)| *code);
        match message {
            Client::Hello if membership.is_none() && session.address == address => {
                let challenge = session.challenge;
                self.control(from, &Server::Challenge(challenge), out);
            }
            Client::Enter {
                challenge,
                room,
                name,
                local,
            } if challenge == session.challenge && session.address == address => {
                if let Some(code) = membership {
                    self.snapshot(code, Some(from), out);
                } else if let Some(reason) = session.rejected.clone() {
                    self.control(from, &Server::Rejected(reason), out);
                } else {
                    self.enter(from, room, name, local, out);
                }
            }
            Client::KeepAlive => {
                if let Some((code, peer)) = session.membership.as_mut() {
                    session.last_seen = now;
                    let changed = session.address != address;
                    session.address = address;
                    if changed {
                        peer.public = address;
                        self.revision += 1;
                    }
                    let code = *code;
                    self.snapshot(code, (!changed).then_some(from), out);
                }
            }
            Client::Leave if session.address == address => self.remove(from, out),
            Client::Relay { to, packet } if session.address == address && to != from => {
                if let (Some(code), Some(target)) = (membership, self.sessions.get(&to)) {
                    if target
                        .membership
                        .as_ref()
                        .is_some_and(|(other, _)| *other == code)
                    {
                        // The relay forwards opaque peer ciphertext only within the room.
                        out.push((target.address, Wire::Peer { from, packet }));
                    }
                }
            }
            _ => {}
        }
    }
}

async fn flush(socket: &UdpSocket, outbox: &mut Outbox) {
    for (address, wire) in outbox.drain(..) {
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
                relay.expire(Instant::now(), &mut outbox);
            }
            datagram = socket.recv_from(&mut input) => {
                let (size, source) = datagram.context("read relay UDP socket")?;
                let SocketAddr::V4(address) = source else { continue };
                let Ok(Wire::Up { from, packet }) = decode(&input[..size]) else { continue };
                if !relay.sessions.contains_key(&from) {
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
                relay.receive(&keys, from, address, packet, Instant::now(), &mut outbox);
            }
        }
        flush(&socket, &mut outbox).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanbridge_shared::{PeerMessage, PEER};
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

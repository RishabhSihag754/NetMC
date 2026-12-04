//! Room coordination shared by the native UDP relay and Cloudflare Worker.
use crate::{
    Challenge, Channel, Client, Identity, KeyPair, PeerInfo, RoomCode, RoomIntent, Server, Wire,
    CONTROL, MAX_PLAYERS,
};
use rand::{rngs::OsRng, Rng};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
};

const MEMBER_TTL: u64 = 15_000;
const PENDING_TTL: u64 = 8_000;
pub const MAX_SESSIONS: usize = 4096;

struct Session {
    channel: Channel,
    challenge: Challenge,
    address: Endpoint,
    last_seen: u64,
    membership: Option<(RoomCode, PeerInfo)>,
    rejected: Option<String>,
}

#[derive(Default)]
pub struct Relay {
    sessions: HashMap<Identity, Session>,
    rooms: HashMap<RoomCode, Vec<Identity>>,
    revision: u64,
}

pub type Outbox = Vec<(Endpoint, Wire)>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Endpoint {
    Udp(SocketAddrV4),
    WebSocket(u64),
}

impl Endpoint {
    fn udp(self) -> Option<SocketAddrV4> {
        match self {
            Self::Udp(address) => Some(address),
            Self::WebSocket(_) => None,
        }
    }
}

fn candidate(address: SocketAddrV4) -> bool {
    let ip = address.ip();
    address.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && ip.octets()[..3] != [10, 88, 0]
}

impl Relay {
    pub fn contains(&self, id: &Identity) -> bool {
        self.sessions.contains_key(id)
    }

    pub fn disconnect(&mut self, endpoint: Endpoint, out: &mut Outbox) {
        let ids: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|(id, session)| (session.address == endpoint).then_some(*id))
            .collect();
        for id in ids {
            self.remove(id, out);
        }
    }

    pub fn receive(
        &mut self,
        keys: &KeyPair,
        address: Endpoint,
        wire: Wire,
        now: u64,
        out: &mut Outbox,
    ) {
        let Wire::Up { from, packet } = wire else {
            return;
        };
        self.receive_up(keys, from, address, packet, now, out);
    }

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

    pub fn expire(&mut self, now: u64, out: &mut Outbox) {
        let expired: Vec<_> = self
            .sessions
            .iter()
            .filter_map(|(id, session)| {
                let ttl = if session.membership.is_some() {
                    MEMBER_TTL
                } else {
                    PENDING_TTL
                };
                (now.saturating_sub(session.last_seen) >= ttl).then_some(*id)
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
        public: SocketAddrV4,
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
                self.reject(id, "Room code was not found", out);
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
        let local = if candidate(local) && (local.ip().is_private() || local.ip().is_link_local()) {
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

    fn receive_up(
        &mut self,
        keys: &KeyPair,
        from: Identity,
        address: Endpoint,
        packet: crate::Sealed,
        now: u64,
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
            Client::Enter { .. } | Client::EnterWeb { .. } if session.address == address => {
                let (challenge, room, name, local, public) = match message {
                    Client::Enter {
                        challenge,
                        room,
                        name,
                        local,
                    } => {
                        let Some(public) = address.udp() else { return };
                        (challenge, room, name, local, public)
                    }
                    Client::EnterWeb {
                        challenge,
                        room,
                        name,
                        local,
                        public,
                    } => {
                        if address.udp().is_some() {
                            return;
                        }
                        let public = public
                            .filter(|addr| candidate(*addr))
                            .unwrap_or_else(|| SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
                        (challenge, room, name, local, public)
                    }
                    _ => unreachable!(),
                };
                if challenge != session.challenge {
                    return;
                }
                if let Some(code) = membership {
                    self.snapshot(code, Some(from), out);
                } else if let Some(reason) = session.rejected.clone() {
                    self.control(from, &Server::Rejected(reason), out);
                } else {
                    self.enter(from, room, name, local, public, out);
                }
            }
            Client::KeepAlive
                if session.address == address
                    || (session.address.udp().is_some() && address.udp().is_some()) =>
            {
                if let Some((code, peer)) = session.membership.as_mut() {
                    session.last_seen = now;
                    let changed = session.address != address;
                    session.address = address;
                    if changed {
                        if let Some(public) = address.udp() {
                            peer.public = public;
                        }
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

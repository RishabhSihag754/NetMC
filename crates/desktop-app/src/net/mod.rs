mod adapter;
mod discovery;
pub mod platform;
mod transport;
pub use transport::Address as RelayAddress;

#[cfg(target_os = "macos")]
pub use adapter::run_helper;

use self::{adapter::Adapter, discovery::Ipv4};
use anyhow::{bail, ensure, Context, Result};
use lanbridge_shared::{
    encode, virtual_ip, Challenge, Channel, Client, Identity, KeyPair, PeerInfo, PeerMessage,
    RoomCode, RoomIntent, Server, Wire, CONTROL, FRAGMENT, MAX_PLAYERS, MTU, PEER,
};
use rand::{rngs::OsRng, Rng};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, oneshot},
    time::{interval, timeout, MissedTickBehavior},
};

const HEARTBEAT: Duration = Duration::from_secs(2);
const DIRECT_TTL: Duration = Duration::from_secs(3);
const PUNCH_STEP: Duration = Duration::from_millis(200);
const PUNCH_TIME: Duration = Duration::from_secs(5);
const RELAY_TTL: Duration = Duration::from_secs(12);

#[derive(Clone)]
pub struct Connect {
    pub relay: String,
    pub relay_key: String,
    pub name: String,
    pub intent: RoomIntent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Probing,
    Direct,
    Relayed,
}

#[derive(Clone)]
pub struct PeerState {
    pub info: PeerInfo,
    pub mode: Mode,
    pub ping: Option<u32>,
}

#[derive(Clone, Copy, Default)]
pub struct Counters {
    pub sent: u64,
    pub received: u64,
    pub discovery: u64,
    pub dropped: u64,
}

pub enum Event {
    Log(String),
    Active { code: RoomCode, ip: Ipv4Addr },
    Peers(Vec<PeerState>),
    Counters(Counters),
    Ended(Option<String>),
}

#[derive(Clone)]
pub struct Events {
    pub sender: std::sync::mpsc::Sender<Event>,
    pub ctx: eframe::egui::Context,
}

impl Events {
    fn send(&self, event: Event) {
        let _ = self.sender.send(event);
        self.ctx.request_repaint();
    }

    fn log(&self, message: impl Into<String>) {
        self.send(Event::Log(message.into()));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Path {
    Direct(SocketAddrV4),
    Relay,
}

struct Probe {
    sent: Instant,
    via_relay: bool,
}

struct PartialPacket {
    started: Instant,
    pieces: [Option<Vec<u8>>; 2],
}

struct Peer {
    info: PeerInfo,
    channel: Channel,
    probing_since: Instant,
    direct: Option<(SocketAddrV4, Instant)>,
    probes: HashMap<u64, Probe>,
    direct_ping: Option<u32>,
    relay_ping: Option<(u32, Instant)>,
    fragments: HashMap<u64, PartialPacket>,
    last_mode: Mode,
}

impl Peer {
    fn new(info: PeerInfo, keys: &KeyPair) -> Result<Self> {
        let channel = keys.channel(info.id, PEER)?;
        Ok(Self {
            info,
            channel,
            probing_since: Instant::now(),
            direct: None,
            probes: HashMap::new(),
            direct_ping: None,
            relay_ping: None,
            fragments: HashMap::new(),
            last_mode: Mode::Probing,
        })
    }

    fn direct_path(&self) -> Option<Path> {
        self.direct
            .filter(|(_, at)| at.elapsed() <= DIRECT_TTL)
            .map(|(address, _)| Path::Direct(address))
    }

    fn state(&self) -> PeerState {
        let (mode, ping) = if self.direct_path().is_some() {
            (Mode::Direct, self.direct_ping)
        } else if self.probing_since.elapsed() < DIRECT_TTL {
            (Mode::Probing, None)
        } else {
            let ping = self
                .relay_ping
                .filter(|(_, at)| at.elapsed() <= Duration::from_secs(6));
            (Mode::Relayed, ping.map(|(ms, _)| ms))
        };
        PeerState {
            info: self.info.clone(),
            mode,
            ping,
        }
    }

    fn candidates(&self) -> Vec<Path> {
        if let Some(path) = self.direct_path() {
            return vec![path];
        }
        let mut paths = Vec::with_capacity(2);
        if self.info.public.port() != 0 {
            paths.push(Path::Direct(self.info.public));
        }
        if self.info.local.port() != 0
            && self.info.local != self.info.public
            && self.info.local.ip().octets()[..3] != [10, 88, 0]
        {
            paths.push(Path::Direct(self.info.local));
        }
        paths
    }

    fn probe(&mut self, punch: bool, paths: Vec<Path>, out: &mut Vec<Outbound>) -> Result<()> {
        let token = OsRng.gen();
        for path in paths {
            let message = if punch {
                PeerMessage::Punch(token)
            } else {
                PeerMessage::Ping(token)
            };
            self.queue(path, &message, out)?;
            self.probes.insert(
                token,
                Probe {
                    sent: Instant::now(),
                    via_relay: path == Path::Relay,
                },
            );
        }
        Ok(())
    }

    fn queue(&mut self, path: Path, message: &PeerMessage, out: &mut Vec<Outbound>) -> Result<()> {
        let packet = self.channel.seal(message)?;
        out.push(Outbound {
            to: self.info.id,
            path,
            packet,
        });
        Ok(())
    }

    fn pong(&mut self, token: u64, path: Path) {
        let Some(probe) = self.probes.remove(&token) else {
            return;
        };
        if (path == Path::Relay) != probe.via_relay || probe.sent.elapsed() > DIRECT_TTL {
            return;
        }
        let ping = probe.sent.elapsed().as_millis() as u32;
        let now = Instant::now();
        match path {
            Path::Direct(address) => {
                self.direct = Some((address, now));
                self.direct_ping = Some(ping);
            }
            Path::Relay => self.relay_ping = Some((ping, now)),
        }
    }

    fn reassemble(&mut self, packet: u64, index: u8, count: u8, bytes: Vec<u8>) -> Option<Vec<u8>> {
        if count == 1 {
            return (index == 0 && !bytes.is_empty() && bytes.len() <= FRAGMENT).then_some(bytes);
        }
        if count != 2
            || index >= count
            || bytes.is_empty()
            || bytes.len() > FRAGMENT
            || (index == 0 && bytes.len() != FRAGMENT)
            || (index == 1 && bytes.len() > MTU - FRAGMENT)
        {
            return None;
        }
        if self.fragments.len() >= 128 && !self.fragments.contains_key(&packet) {
            return None;
        }
        let entry = self
            .fragments
            .entry(packet)
            .or_insert_with(|| PartialPacket {
                started: Instant::now(),
                pieces: [None, None],
            });
        entry.pieces[usize::from(index)] = Some(bytes);
        if entry.pieces.iter().all(Option::is_some) {
            let chunks = self.fragments.remove(&packet)?;
            return Some(chunks.pieces.into_iter().flatten().flatten().collect());
        }
        None
    }
}

struct Outbound {
    to: Identity,
    path: Path,
    packet: lanbridge_shared::Sealed,
}

struct Session {
    udp: UdpSocket,
    relay: transport::Relay,
    public: Option<SocketAddrV4>,
    local: SocketAddrV4,
    keys: KeyPair,
    control: Channel,
    events: Events,
}

impl Session {
    async fn connect(config: &Connect, events: Events) -> Result<Self> {
        let mut key = [0; 32];
        hex::decode_to_slice(config.relay_key.trim(), &mut key)
            .context("Settings requires the relay's 64-character public key")?;
        let transport::Connected {
            relay,
            udp,
            local,
            public,
        } = transport::Relay::connect(RelayAddress::parse(&config.relay)?).await?;
        let keys = KeyPair::generate();
        let control = keys.channel(key, CONTROL)?;
        Ok(Self {
            udp,
            relay,
            public,
            local,
            keys,
            control,
            events,
        })
    }

    async fn send(&self, address: SocketAddrV4, wire: Wire) -> Result<()> {
        let bytes = encode(&wire)?;
        self.udp
            .send_to(&bytes, address)
            .await
            .with_context(|| format!("send UDP to {address}"))?;
        Ok(())
    }

    async fn control(&mut self, message: Client) -> Result<()> {
        let packet = self.control.seal(&message)?;
        self.relay
            .send(
                &self.udp,
                Wire::Up {
                    from: self.keys.public(),
                    packet,
                },
            )
            .await
    }

    fn entry(&self, challenge: Challenge, config: &Connect) -> Client {
        let local = self.local;
        let room = config.intent;
        let name = config.name.clone();
        match self.relay {
            transport::Relay::Udp(_) => Client::Enter {
                challenge,
                room,
                name,
                local,
            },
            transport::Relay::WebSocket(_) => Client::EnterWeb {
                challenge,
                room,
                name,
                local,
                public: self.public,
            },
        }
    }

    async fn enter(&mut self, config: &Connect) -> Result<Room> {
        self.events.log(format!(
            "Registering UDP {} with relay {}",
            self.local, config.relay
        ));
        let mut challenge: Option<Challenge> = None;
        let mut attempts = interval(Duration::from_millis(400));
        attempts.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut input = vec![0; 65_536];
        timeout(Duration::from_secs(8), async {
            loop {
                tokio::select! {
                    _ = attempts.tick() => {
                        let message = challenge.map_or_else(|| Client::Hello, |challenge| self.entry(challenge, config));
                        self.control(message).await?;
                    }
                    received = self.relay.recv(&self.udp, &mut input) => {
                        let (Wire::Down(packet), None) = received? else { continue };
                        match self.control.open::<Server>(packet) {
                            Ok(Server::Challenge(value)) if challenge != Some(value) => {
                                challenge = Some(value);
                                self.control(self.entry(value, config)).await?;
                            }
                            Ok(Server::Room { code, revision, members }) =>
                                return Room::new(code, revision, members, &self.keys),
                            Ok(Server::Rejected(reason)) => bail!("{reason}"),
                            _ => {}
                        }
                    }
                }
            }
        }).await.context("relay did not respond. Check the address, key, and network connectivity")?
    }

    async fn run(&mut self, config: &Connect, mut ping: mpsc::Receiver<Identity>) -> Result<()> {
        let mut room = self.enter(config).await?;
        if room.public.port() != 0 {
            self.events
                .log(format!("Public UDP endpoint {}", room.public));
        } else {
            self.events
                .log("Public UDP discovery unavailable. WebSocket relay remains active.");
        }
        self.events.log("Starting the virtual adapter");
        let mut keepalive = interval(HEARTBEAT);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let events = self.events.clone();
        let mut adapter_task = Box::pin(Adapter::start(room.slot, &events));
        let mut adapter = loop {
            tokio::select! {
                result = &mut adapter_task => break result?,
                _ = keepalive.tick() => self.control(Client::KeepAlive).await?,
            }
        };
        self.events.log(adapter.label.clone());
        let ip = virtual_ip(room.slot);
        let mut discovery = match discovery::Listener::bind(*self.local.ip(), ip) {
            Ok(listener) => {
                self.events
                    .log("Minecraft multicast listener ready on UDP 4445");
                Some(listener)
            }
            Err(error) => {
                self.events.log(format!("Physical Minecraft multicast listener unavailable: {error}. TUN discovery remains active."));
                None
            }
        };
        self.events.send(Event::Active {
            code: room.code,
            ip,
        });
        self.events.send(Event::Peers(room.states()));

        let writer = adapter.writer();
        let mut udp = vec![0; 65_536];
        let mut announcement = vec![0; 65_536];
        let mut punches = interval(PUNCH_STEP);
        punches.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut out = Vec::new();
        let mut counters = Counters::default();
        let mut last_relay = Instant::now();
        let mut send_error_reported = false;

        // A single owner updates peer paths and reassembles packets. TUN I/O
        // uses bounded channels so OS backpressure cannot stall heartbeats.
        loop {
            tokio::select! {
                _ = keepalive.tick() => {
                    ensure!(last_relay.elapsed() <= RELAY_TTL, "relay connection timed out");
                    self.control(Client::KeepAlive).await?;
                    for peer in room.peers.values_mut() {
                        peer.probe(false, peer.candidates(), &mut out)?;
                        if peer.direct_path().is_none() {
                            peer.probe(false, vec![Path::Relay], &mut out)?;
                        }
                    }
                    self.events.send(Event::Counters(counters));
                }
                _ = punches.tick() => {
                    room.sweep(&self.events, &mut out)?;
                }
                Some(id) = ping.recv() => {
                    if let Some(peer) = room.peers.get_mut(&id) {
                        if let Some(path) = peer.direct_path() {
                            peer.probe(false, vec![path], &mut out)?;
                        } else {
                            peer.probe(false, vec![Path::Relay], &mut out)?;
                        }
                    }
                }
                packet = adapter.recv() => {
                    let packet = packet?;
                    if let Some(header) = Ipv4::parse(&packet) {
                        if header.discovery {
                            if let Some(listener) = &mut discovery {
                                listener.observe_tun(&packet);
                            }
                        }
                        room.forward(ip, header, &packet, &mut counters, &mut out)?;
                    }
                }
                _ = writer.closed() => bail!("TUN writer stopped"),
                receipt = async {
                    match &discovery {
                        Some(listener) => listener.recv(&mut announcement).await,
                        None => std::future::pending().await,
                    }
                } => {
                    match receipt {
                        Ok((size, source)) => {
                            if let Some(packet) = discovery.as_ref().and_then(|listener| listener.announcement(source, &announcement[..size])) {
                                if let Some(header) = Ipv4::parse(&packet) {
                                    room.forward(ip, header, &packet, &mut counters, &mut out)?;
                                }
                            }
                        }
                        Err(error) => {
                            self.events.log(format!("Minecraft multicast listener stopped: {error}"));
                            discovery = None;
                        }
                    }
                }
                received = self.relay.recv(&self.udp, &mut udp) => {
                    let (wire, source) = received.context("receive game datagram")?;
                    match wire {
                        Wire::Down(packet) if source.is_none() => {
                            if let Ok(Server::Room { code, revision, members }) = self.control.open(packet) {
                                if code == room.code {
                                    last_relay = Instant::now();
                                    if revision > room.revision {
                                        room.refresh(revision, members, &self.keys, &self.events)?;
                                    }
                                }
                            }
                        }
                        Wire::Peer { from, packet } => {
                            let path = source.map_or(Path::Relay, Path::Direct);
                            if let Some(packet) = room.receive_peer(from, packet, path, ip, &mut out)? {
                                if writer.try_send(packet).is_ok() {
                                    counters.received += 1;
                                } else {
                                    counters.dropped += 1;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            for message in out.drain(..) {
                let result = match message.path {
                    Path::Direct(address) => {
                        self.send(
                            address,
                            Wire::Peer {
                                from: self.keys.public(),
                                packet: message.packet,
                            },
                        )
                        .await
                    }
                    Path::Relay => {
                        self.control(Client::Relay {
                            to: message.to,
                            packet: message.packet,
                        })
                        .await
                    }
                };
                if let Err(error) = result {
                    counters.dropped += 1;
                    if !send_error_reported {
                        self.events.log(format!("UDP send failed: {error:#}"));
                        send_error_reported = true;
                    }
                }
            }
        }
    }
}

struct Room {
    code: RoomCode,
    revision: u64,
    slot: u8,
    public: SocketAddrV4,
    peers: HashMap<Identity, Peer>,
}

impl Room {
    fn new(code: RoomCode, revision: u64, members: Vec<PeerInfo>, keys: &KeyPair) -> Result<Self> {
        let me = members
            .iter()
            .find(|peer| peer.id == keys.public())
            .context("room snapshot has no local player")?;
        ensure!(
            (1..=MAX_PLAYERS).contains(&me.slot),
            "relay assigned an invalid slot"
        );
        let mut room = Self {
            code,
            revision,
            slot: me.slot,
            public: me.public,
            peers: HashMap::new(),
        };
        for info in members.into_iter().filter(|peer| peer.id != keys.public()) {
            room.peers.insert(info.id, Peer::new(info, keys)?);
        }
        Ok(room)
    }

    fn refresh(
        &mut self,
        revision: u64,
        members: Vec<PeerInfo>,
        keys: &KeyPair,
        events: &Events,
    ) -> Result<()> {
        let me = members
            .iter()
            .find(|peer| peer.id == keys.public())
            .context("relay removed the local player")?;
        ensure!(
            me.slot == self.slot,
            "relay changed the local address during the session"
        );
        self.revision = revision;
        self.peers.retain(|id, peer| {
            let present = members.iter().any(|member| member.id == *id);
            if !present {
                events.log(format!("{} left the room", peer.info.name));
            }
            present
        });
        for info in members.into_iter().filter(|peer| peer.id != keys.public()) {
            if let Some(peer) = self.peers.get_mut(&info.id) {
                if peer.info.public != info.public || peer.info.local != info.local {
                    peer.direct = None;
                    peer.probing_since = Instant::now();
                    events.log(format!(
                        "{} changed endpoints. Probing direct UDP",
                        info.name
                    ));
                }
                peer.info = info;
            } else if (1..=MAX_PLAYERS).contains(&info.slot) {
                events.log(format!("{} joined. Probing direct UDP", info.name));
                self.peers.insert(info.id, Peer::new(info, keys)?);
            }
        }
        events.send(Event::Peers(self.states()));
        Ok(())
    }

    fn states(&self) -> Vec<PeerState> {
        let mut peers: Vec<_> = self.peers.values().map(Peer::state).collect();
        peers.sort_by_key(|peer| peer.info.slot);
        peers
    }

    fn sweep(&mut self, events: &Events, out: &mut Vec<Outbound>) -> Result<()> {
        for peer in self.peers.values_mut() {
            peer.probes
                .retain(|_, probe| probe.sent.elapsed() <= DIRECT_TTL);
            peer.fragments
                .retain(|_, fragment| fragment.started.elapsed() <= Duration::from_secs(2));
            if peer.probing_since.elapsed() < PUNCH_TIME {
                peer.probe(true, peer.candidates(), out)?;
            }
            let mode = peer.state().mode;
            if mode != peer.last_mode {
                events.log(format!(
                    "{} · {}",
                    peer.info.name,
                    match mode {
                        Mode::Probing => "probing direct UDP",
                        Mode::Direct => "direct UDP acknowledged",
                        Mode::Relayed => "using encrypted relay",
                    }
                ));
                peer.last_mode = mode;
            }
        }
        if !self.peers.is_empty() {
            events.send(Event::Peers(self.states()));
        }
        Ok(())
    }

    fn forward(
        &mut self,
        ip: Ipv4Addr,
        header: Ipv4,
        raw: &[u8],
        counters: &mut Counters,
        out: &mut Vec<Outbound>,
    ) -> Result<()> {
        // Capture only locally sourced game traffic for this room, never
        // route arbitrary IPv4 destinations or re-tunnel injected packets.
        if header.source != ip {
            return Ok(());
        }
        let packet = OsRng.gen();
        let count = raw.len().div_ceil(FRAGMENT) as u8;
        let mut forwarded = false;
        for peer in self.peers.values_mut() {
            if header.discovery || header.destination == virtual_ip(peer.info.slot) {
                let path = peer.direct_path().unwrap_or(Path::Relay);
                for (index, bytes) in raw.chunks(FRAGMENT).enumerate() {
                    peer.queue(
                        path,
                        &PeerMessage::Ip {
                            packet,
                            index: index as u8,
                            count,
                            bytes: bytes.to_vec(),
                        },
                        out,
                    )?;
                }
                forwarded = true;
            }
        }
        if forwarded {
            counters.sent += 1;
            counters.discovery += u64::from(header.discovery);
        }
        Ok(())
    }

    fn receive_peer(
        &mut self,
        from: Identity,
        sealed: lanbridge_shared::Sealed,
        path: Path,
        ip: Ipv4Addr,
        out: &mut Vec<Outbound>,
    ) -> Result<Option<Vec<u8>>> {
        let Some(peer) = self.peers.get_mut(&from) else {
            return Ok(None);
        };
        let Ok(message) = peer.channel.open::<PeerMessage>(sealed) else {
            return Ok(None);
        };
        match message {
            PeerMessage::Punch(token) | PeerMessage::Ping(token) => {
                peer.queue(path, &PeerMessage::Pong(token), out)?;
            }
            PeerMessage::Pong(token) => peer.pong(token, path),
            PeerMessage::Ip {
                packet,
                index,
                count,
                bytes,
            } => {
                if let Some(bytes) = peer.reassemble(packet, index, count, bytes) {
                    if Ipv4::parse(&bytes).is_some_and(|header| {
                        header.source == virtual_ip(peer.info.slot)
                            && (header.destination == ip || header.discovery)
                    }) {
                        return Ok(Some(bytes));
                    }
                }
            }
        }
        Ok(None)
    }
}

pub async fn start(
    config: Connect,
    events: Events,
    mut stop: oneshot::Receiver<()>,
    ping: mpsc::Receiver<Identity>,
) {
    let result = async {
        #[cfg(not(target_os = "macos"))]
        ensure!(
            platform::elevated(),
            "administrator access is required to start the virtual adapter"
        );
        let mut session = tokio::select! {
            result = Session::connect(&config, events.clone()) => result?,
            _ = &mut stop => return Ok(()),
        };
        let result = tokio::select! {
            result = session.run(&config, ping) => result,
            _ = &mut stop => Ok(()),
        };
        // Repeat the authenticated leave; membership also expires after a
        // short timeout if every UDP datagram is lost or the app is killed.
        for _ in 0..3 {
            let _ = session.control(Client::Leave).await;
        }
        result
    }
    .await;
    events.send(Event::Ended(
        result
            .err()
            .map(|error: anyhow::Error| format!("{error:#}")),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_ack_sets_latency_and_an_expired_path_falls_back() {
        let local = KeyPair::generate();
        let remote = KeyPair::generate();
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 45002);
        let mut peer = Peer::new(
            PeerInfo {
                id: remote.public(),
                name: "Guest".into(),
                slot: 2,
                public: address,
                local: address,
            },
            &local,
        )
        .unwrap();
        let mut other = remote.channel(local.public(), PEER).unwrap();
        let mut out = Vec::new();

        peer.probe(true, peer.candidates(), &mut out).unwrap();
        let probe = out.pop().unwrap();
        let PeerMessage::Punch(token) = other.open(probe.packet).unwrap() else {
            panic!("expected punch")
        };
        assert_eq!(peer.state().mode, Mode::Probing);
        peer.pong(token, probe.path);
        assert_eq!(peer.state().mode, Mode::Direct);
        assert!(peer.state().ping.is_some());

        let expired = Instant::now() - DIRECT_TTL - Duration::from_millis(1);
        peer.probing_since = expired;
        peer.direct = Some((address, expired));
        assert_eq!(peer.state().mode, Mode::Relayed);
        assert_eq!(peer.direct_path().unwrap_or(Path::Relay), Path::Relay);
    }

    #[test]
    fn reassembly_accepts_out_of_order_fragments_up_to_the_tun_mtu() {
        let local = KeyPair::generate();
        let remote = KeyPair::generate();
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 45002);
        let mut peer = Peer::new(
            PeerInfo {
                id: remote.public(),
                name: "Guest".into(),
                slot: 2,
                public: address,
                local: address,
            },
            &local,
        )
        .unwrap();
        assert!(peer
            .reassemble(1, 1, 2, vec![0; MTU - FRAGMENT + 1])
            .is_none());
        assert!(peer.reassemble(1, 1, 2, vec![1; MTU - FRAGMENT]).is_none());
        let packet = peer.reassemble(1, 0, 2, vec![0; FRAGMENT]).unwrap();
        assert_eq!(packet.len(), MTU);
        assert_eq!(packet[FRAGMENT - 1], 0);
        assert_eq!(packet[FRAGMENT], 1);
        assert!(peer.fragments.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires a running Cloudflare relay and its public key"]
    async fn cloudflare_room_relays_encrypted_packets() -> Result<()> {
        let config = Connect {
            relay: std::env::var("LANBRIDGE_TEST_WORKER_URL")?,
            relay_key: std::env::var("LANBRIDGE_TEST_WORKER_KEY")?,
            name: "Host".into(),
            intent: RoomIntent::Create,
        };
        let (sender, _receiver) = std::sync::mpsc::channel();
        let events = Events {
            sender,
            ctx: eframe::egui::Context::default(),
        };
        let mut host = Session::connect(&config, events.clone()).await?;
        let room = host.enter(&config).await?;
        assert_eq!(room.slot, 1);
        let guest_config = Connect {
            name: "Guest".into(),
            intent: RoomIntent::Join(room.code),
            ..config
        };
        let mut guest = Session::connect(&guest_config, events).await?;
        let guest_room = guest.enter(&guest_config).await?;
        assert_eq!(guest_room.slot, 2);
        assert!(guest_room.peers.contains_key(&host.keys.public()));

        let mut sender = host.keys.channel(guest.keys.public(), PEER)?;
        let packet = sender.seal(&PeerMessage::Ping(42))?;
        host.control(Client::Relay {
            to: guest.keys.public(),
            packet,
        })
        .await?;
        let mut buffer = vec![0; 65_536];
        timeout(Duration::from_secs(5), async {
            loop {
                let (wire, source) = guest.relay.recv(&guest.udp, &mut buffer).await?;
                if let Wire::Peer { from, packet } = wire {
                    assert!(source.is_none());
                    assert_eq!(from, host.keys.public());
                    let mut receiver = guest.keys.channel(from, PEER)?;
                    assert!(matches!(
                        receiver.open::<PeerMessage>(packet)?,
                        PeerMessage::Ping(42)
                    ));
                    return Ok(());
                }
            }
        })
        .await?
    }
}

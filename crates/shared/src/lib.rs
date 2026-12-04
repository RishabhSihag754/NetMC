pub mod relay;

// Enable the Web Crypto entropy backend for rand on Workers.
#[cfg(target_arch = "wasm32")]
use getrandom as _;

use anyhow::{anyhow, bail, ensure, Result};
use bincode::Options;
use chacha20poly1305::{aead::Aead, KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use rand::{rngs::OsRng, Rng};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::Sha256;
use std::net::{Ipv4Addr, SocketAddrV4};
use x25519_dalek::{PublicKey, StaticSecret};

pub const PORT: u16 = 41888;
pub const MTU: usize = 1420;
pub const MAX_PLAYERS: u8 = 8;
pub const PREFIX: u8 = 24;
pub const MAX_DATAGRAM: usize = 1232;
pub const FRAGMENT: usize = 1000;
pub type Identity = [u8; 32];
pub type Challenge = [u8; 16];
const MAGIC: &[u8; 4] = b"LB01";
const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

pub fn virtual_ip(slot: u8) -> Ipv4Addr {
    Ipv4Addr::new(10, 88, 0, slot)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct RoomCode([u8; 6]);

impl RoomCode {
    pub fn random() -> Self {
        Self(std::array::from_fn(|_| {
            ALPHABET[OsRng.gen_range(0..ALPHABET.len())]
        }))
    }

    pub fn valid(self) -> bool {
        self.0.iter().all(|c| ALPHABET.contains(c))
    }
}

impl std::str::FromStr for RoomCode {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let code = s.trim().to_ascii_uppercase();
        let bytes = match code.as_bytes() {
            [a, b, c, b'-', d, e, f] | [a, b, c, d, e, f] => [*a, *b, *c, *d, *e, *f],
            _ => bail!("Enter a six-character room code such as K9X-4M2"),
        };
        let code = Self(bytes);
        ensure!(code.valid(), "Room code contains an unsupported character");
        Ok(code)
    }
}

impl std::fmt::Display for RoomCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self.0.map(char::from);
        for c in &bytes[..3] {
            write!(f, "{c}")?;
        }
        write!(f, "-")?;
        for c in &bytes[3..] {
            write!(f, "{c}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum RoomIntent {
    Create,
    Join(RoomCode),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub id: Identity,
    pub name: String,
    pub slot: u8,
    pub public: SocketAddrV4,
    pub local: SocketAddrV4,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Client {
    Hello,
    Enter {
        challenge: Challenge,
        room: RoomIntent,
        name: String,
        local: SocketAddrV4,
    },
    KeepAlive,
    Leave,
    Relay {
        to: Identity,
        packet: Sealed,
    },
    // Append variants to keep the original UDP wire discriminants stable.
    EnterWeb {
        challenge: Challenge,
        room: RoomIntent,
        name: String,
        local: SocketAddrV4,
        public: Option<SocketAddrV4>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Server {
    Challenge(Challenge),
    Room {
        code: RoomCode,
        revision: u64,
        members: Vec<PeerInfo>,
    },
    Rejected(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum PeerMessage {
    Punch(u64),
    Ping(u64),
    Pong(u64),
    Ip {
        packet: u64,
        index: u8,
        count: u8,
        bytes: Vec<u8>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Sealed {
    sequence: u64,
    nonce_prefix: [u8; 16],
    bytes: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Wire {
    Up { from: Identity, packet: Sealed },
    Down(Sealed),
    Peer { from: Identity, packet: Sealed },
}

fn codec() -> impl Options {
    bincode::DefaultOptions::new()
        .with_limit(MAX_DATAGRAM as u64)
        .reject_trailing_bytes()
}

pub fn encode(wire: &Wire) -> Result<Vec<u8>> {
    let mut bytes = MAGIC.to_vec();
    bytes.extend(codec().serialize(wire)?);
    ensure!(bytes.len() <= MAX_DATAGRAM, "datagram exceeds size limit");
    Ok(bytes)
}

pub fn decode(bytes: &[u8]) -> Result<Wire> {
    ensure!(bytes.len() <= MAX_DATAGRAM, "oversized datagram");
    let payload = bytes
        .strip_prefix(MAGIC)
        .ok_or_else(|| anyhow!("unknown protocol"))?;
    Ok(codec().deserialize(payload)?)
}

pub struct KeyPair {
    secret: StaticSecret,
    public: Identity,
}

impl KeyPair {
    pub fn generate() -> Self {
        Self::new(StaticSecret::random_from_rng(OsRng))
    }

    pub fn from_bytes(bytes: Identity) -> Self {
        Self::new(StaticSecret::from(bytes))
    }

    fn new(secret: StaticSecret) -> Self {
        let public = PublicKey::from(&secret).to_bytes();
        Self { secret, public }
    }

    pub fn secret_bytes(&self) -> Identity {
        self.secret.to_bytes()
    }

    pub fn public(&self) -> Identity {
        self.public
    }

    pub fn channel(&self, remote: Identity, purpose: &[u8]) -> Result<Channel> {
        let shared = self.secret.diffie_hellman(&PublicKey::from(remote));
        ensure!(shared.was_contributory(), "invalid remote public key");
        let local = self.public();
        let hkdf = Hkdf::<Sha256>::new(Some(MAGIC), shared.as_bytes());
        let cipher = |from: Identity, to: Identity| {
            let mut key = chacha20poly1305::Key::default();
            let context = [purpose, from.as_slice(), to.as_slice()].concat();
            hkdf.expand(&context, key.as_mut_slice())
                .expect("fixed 32-byte key");
            XChaCha20Poly1305::new(&key)
        };
        Ok(Channel {
            send: cipher(local, remote),
            receive: cipher(remote, local),
            next: OsRng.gen_range(0..(1u64 << 62)),
            nonce_prefix: OsRng.gen(),
            replay: Replay::default(),
        })
    }
}

#[derive(Default)]
struct Replay {
    newest: u64,
    seen: u128,
}

impl Replay {
    fn accepts(&self, seq: u64) -> bool {
        if seq > self.newest {
            return true;
        }
        let age = self.newest - seq;
        age < 128 && self.seen & (1 << age) == 0
    }

    fn record(&mut self, seq: u64) {
        if seq > self.newest {
            let shift = self.newest.abs_diff(seq);
            self.seen = if shift < 128 { self.seen << shift } else { 0 };
            self.newest = seq;
        }
        self.seen |= 1 << (self.newest - seq);
    }
}

pub const CONTROL: &[u8] = b"relay-control";
pub const PEER: &[u8] = b"peer-data";

pub struct Channel {
    send: XChaCha20Poly1305,
    receive: XChaCha20Poly1305,
    next: u64,
    nonce_prefix: [u8; 16],
    replay: Replay,
}

fn nonce(sequence: u64, prefix: [u8; 16]) -> XNonce {
    let mut nonce = XNonce::default();
    nonce[..16].copy_from_slice(&prefix);
    nonce[16..].copy_from_slice(&sequence.to_be_bytes());
    nonce
}

impl Channel {
    pub fn seal(&mut self, message: &impl Serialize) -> Result<Sealed> {
        let sequence = self.next;
        self.next = sequence
            .checked_add(1)
            .ok_or_else(|| anyhow!("packet counter exhausted"))?;
        let plaintext = codec().serialize(message)?;
        let nonce_prefix = self.nonce_prefix;
        let bytes = self
            .send
            .encrypt(&nonce(sequence, nonce_prefix), plaintext.as_ref())
            .map_err(|_| anyhow!("could not encrypt packet"))?;
        Ok(Sealed {
            sequence,
            nonce_prefix,
            bytes,
        })
    }

    pub fn open<T: DeserializeOwned>(&mut self, packet: Sealed) -> Result<T> {
        ensure!(
            self.replay.accepts(packet.sequence),
            "duplicate or expired packet"
        );
        let plaintext = self
            .receive
            .decrypt(
                &nonce(packet.sequence, packet.nonce_prefix),
                packet.bytes.as_ref(),
            )
            .map_err(|_| anyhow!("packet authentication failed"))?;
        let message = codec().deserialize(&plaintext)?;
        self.replay.record(packet.sequence);
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_authenticate_and_accept_reordering_once() {
        let a = KeyPair::generate();
        let b = KeyPair::generate();
        let mut tx = a.channel(b.public(), PEER).unwrap();
        let mut rx = b.channel(a.public(), PEER).unwrap();
        let first = tx.seal(&13u8).unwrap();
        let second = tx.seal(&24u8).unwrap();
        assert_eq!(rx.open::<u8>(second).unwrap(), 24);
        let copy = Sealed {
            sequence: first.sequence,
            nonce_prefix: first.nonce_prefix,
            bytes: first.bytes.clone(),
        };
        assert_eq!(rx.open::<u8>(first).unwrap(), 13);
        assert!(rx.open::<u8>(copy).is_err());
        let mut tampered = tx.seal(&42u8).unwrap();
        tampered.bytes[0] ^= 1;
        assert!(rx.open::<u8>(tampered).is_err());
    }

    #[test]
    fn full_relay_fragment_fits_ipv6_udp_budget() {
        let mut channel = KeyPair::generate()
            .channel(KeyPair::generate().public(), CONTROL)
            .unwrap();
        let packet = channel
            .seal(&PeerMessage::Ip {
                packet: u64::MAX,
                index: 0,
                count: 2,
                bytes: vec![0; FRAGMENT],
            })
            .unwrap();
        let packet = channel
            .seal(&Client::Relay {
                to: [3; 32],
                packet,
            })
            .unwrap();
        assert!(
            encode(&Wire::Up {
                from: [4; 32],
                packet
            })
            .unwrap()
            .len()
                <= MAX_DATAGRAM
        );
    }

    #[test]
    fn codes_normalize() {
        let code: RoomCode = " k9x4m2 ".parse().unwrap();
        assert_eq!(code.to_string(), "K9X-4M2");
        assert!("KI1-0O2".parse::<RoomCode>().is_err());
    }
}

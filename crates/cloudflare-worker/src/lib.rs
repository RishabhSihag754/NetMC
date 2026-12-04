#![cfg(target_arch = "wasm32")]

use lanbridge_shared::{
    decode, encode,
    relay::{Endpoint, Outbox, Relay},
    Identity, KeyPair, Wire,
};
use std::{cell::RefCell, collections::HashMap};
use worker::*;

const MAX_SOCKETS: usize = 512;
const MAX_PER_IP: usize = 24;
const IDLE_MS: u64 = 20_000;

#[event(fetch)]
pub async fn fetch(request: Request, env: Env, _: Context) -> Result<Response> {
    match (request.method(), request.path().as_str()) {
        (Method::Get, "/health") => Response::ok("LanBridge relay"),
        (Method::Get, "/relay") => {
            env.durable_object("ROOMS")?
                .get_by_name("lanbridge-v1")?
                .fetch_with_request(request)
                .await
        }
        _ => Response::error("Not found", 404),
    }
}

struct Connection {
    socket: WebSocket,
    ip: String,
    identity: Option<Identity>,
    last_seen: u64,
}

#[derive(Default)]
struct Live {
    relay: Relay,
    sockets: HashMap<u64, Connection>,
    next_id: u64,
    last_sweep: u64,
}

impl Live {
    fn flush(&self, out: Outbox) {
        for (endpoint, wire) in out {
            let Endpoint::WebSocket(id) = endpoint else {
                continue;
            };
            let Some(connection) = self.sockets.get(&id) else {
                continue;
            };
            if let Ok(bytes) = encode(&wire) {
                let _ = connection.socket.send_with_bytes(bytes);
            }
        }
    }

    fn remove(&mut self, id: u64, out: &mut Outbox) {
        self.sockets.remove(&id);
        self.relay.disconnect(Endpoint::WebSocket(id), out);
    }

    fn sweep(&mut self, now: u64, out: &mut Outbox) {
        if now.saturating_sub(self.last_sweep) < 1000 {
            return;
        }
        self.last_sweep = now;
        self.relay.expire(now, out);
        let expired: Vec<_> = self
            .sockets
            .iter()
            .filter_map(|(&id, connection)| {
                (now.saturating_sub(connection.last_seen) > IDLE_MS).then_some(id)
            })
            .collect();
        for id in expired {
            if let Some(connection) = self.sockets.get(&id) {
                let _ = connection
                    .socket
                    .close(Some(1001), Some("Relay connection idle"));
            }
            self.remove(id, out);
        }
    }
}

#[durable_object]
pub struct Rooms {
    state: State,
    key: Option<KeyPair>,
    live: RefCell<Live>,
}

impl Rooms {
    fn detach(&self, socket: WebSocket) -> Result<()> {
        let Some(id) = socket.deserialize_attachment::<u64>()? else {
            return Ok(());
        };
        let mut state = self.live.borrow_mut();
        if !state
            .sockets
            .get(&id)
            .is_some_and(|connection| connection.socket == socket)
        {
            return Ok(());
        }
        let mut out = Vec::new();
        state.remove(id, &mut out);
        state.flush(out);
        Ok(())
    }
}

impl DurableObject for Rooms {
    fn new(state: State, env: Env) -> Self {
        // Rooms are ephemeral. After a restart the previous socket handles
        // survive hibernation, but their room keys do not. Force a fresh join.
        for socket in state.get_websockets() {
            let _ = socket.close(Some(1012), Some("Relay restarted; reconnect to the room"));
        }
        let key = env
            .secret("LANBRIDGE_RELAY_SECRET")
            .ok()
            .and_then(|secret| {
                let mut bytes = [0; 32];
                hex::decode_to_slice(secret.to_string().trim(), &mut bytes).ok()?;
                (bytes != [0; 32]).then(|| KeyPair::from_bytes(bytes))
            });
        Self {
            state,
            key,
            live: RefCell::new(Live {
                next_id: (js_sys::Date::now() as u64) << 10,
                ..Live::default()
            }),
        }
    }

    async fn fetch(&self, request: Request) -> Result<Response> {
        if !request
            .headers()
            .get("Upgrade")?
            .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
        {
            return Response::error("WebSocket upgrade required", 426);
        }
        if self.key.is_none() {
            return Response::error("Relay secret missing or invalid", 503);
        }
        let now = js_sys::Date::now() as u64;
        let ip = request
            .headers()
            .get("CF-Connecting-IP")?
            .unwrap_or_default();
        let mut live = self.live.borrow_mut();
        let mut out = Vec::new();
        live.sweep(now, &mut out);
        live.flush(out);
        if live.sockets.len() >= MAX_SOCKETS
            || live.sockets.values().filter(|c| c.ip == ip).count() >= MAX_PER_IP
        {
            return Response::error("Relay connection limit reached", 429);
        }
        let WebSocketPair { client, server } = WebSocketPair::new()?;
        live.next_id += 1;
        let id = live.next_id;
        self.state.accept_web_socket(&server);
        server.serialize_attachment(id)?;
        live.sockets.insert(
            id,
            Connection {
                socket: server,
                ip,
                identity: None,
                last_seen: now,
            },
        );
        Response::from_websocket(client)
    }

    async fn websocket_message(
        &self,
        socket: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        let (Some(key), WebSocketIncomingMessage::Binary(bytes)) = (&self.key, message) else {
            return Ok(());
        };
        let Some(id) = socket.deserialize_attachment::<u64>()? else {
            return Ok(());
        };
        let Ok(wire @ Wire::Up { from, .. }) = decode(&bytes) else {
            return Ok(());
        };
        let mut live = self.live.borrow_mut();
        let now = js_sys::Date::now() as u64;
        let mut out = Vec::new();
        live.sweep(now, &mut out);
        if let Some(connection) = live.sockets.get_mut(&id) {
            // A connection gets one identity, limiting session allocation
            // even before the handshake proves possession of its key.
            if connection.socket == socket && *connection.identity.get_or_insert(from) == from {
                connection.last_seen = now;
                live.relay
                    .receive(key, Endpoint::WebSocket(id), wire, now, &mut out);
            }
        }
        live.flush(out);
        Ok(())
    }

    async fn websocket_close(&self, socket: WebSocket, _: usize, _: String, _: bool) -> Result<()> {
        self.detach(socket)
    }

    async fn websocket_error(&self, socket: WebSocket, _: Error) -> Result<()> {
        self.detach(socket)
    }
}

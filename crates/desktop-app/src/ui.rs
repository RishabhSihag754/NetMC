mod server_panel;

use crate::{net, updater};
use anyhow::{ensure, Context, Result};
use eframe::egui::{
    self, Align, Button, Color32, Context as EguiContext, Frame, Layout, Margin, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Ui, Vec2,
};
use lanbridge_shared::{virtual_ip, Identity, RoomCode, RoomIntent};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    path::PathBuf,
    sync::mpsc as sync,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

const BG: Color32 = Color32::from_rgb(9, 9, 11);
const CARD: Color32 = Color32::from_rgb(18, 18, 22);
const BORDER: Color32 = Color32::from_rgb(31, 31, 38);
const TEXT: Color32 = Color32::from_rgb(242, 243, 248);
const MUTED: Color32 = Color32::from_rgb(155, 158, 176);
const CYAN: Color32 = Color32::from_rgb(102, 226, 241);
const GREEN: Color32 = Color32::from_rgb(113, 224, 168);
const AMBER: Color32 = Color32::from_rgb(248, 192, 113);
const RED: Color32 = Color32::from_rgb(253, 145, 151);
const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    name: String,
    relay: String,
    relay_key: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: "Player".into(),
            relay: option_env!("LANBRIDGE_DEFAULT_RELAY")
                .unwrap_or_default()
                .into(),
            relay_key: option_env!("LANBRIDGE_DEFAULT_RELAY_KEY")
                .unwrap_or_default()
                .into(),
        }
    }
}

impl Settings {
    fn path() -> Result<PathBuf> {
        let dirs = directories::ProjectDirs::from("com", "LanBridge", "LanBridge")
            .context("locate LanBridge settings directory")?;
        Ok(dirs.config_dir().join("settings.json"))
    }

    fn load() -> Result<Self> {
        let path = Self::path()?;
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("read LanBridge settings"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("open LanBridge settings"),
        }
    }

    fn validate(&self) -> Result<()> {
        let name = self.name.trim();
        ensure!(
            !name.is_empty() && name.len() <= 32 && !name.chars().any(char::is_control),
            "Player nickname must contain 1–32 bytes and no control characters"
        );
        net::RelayAddress::parse(&self.relay)?;
        let mut key = [0; 32];
        hex::decode_to_slice(self.relay_key.trim(), &mut key)
            .context("Enter the relay's 64-character hex public key")?;
        ensure!(key != [0; 32], "Enter a valid relay public key");
        Ok(())
    }

    fn save(&self) -> Result<()> {
        self.validate()?;
        let path = Self::path()?;
        let parent = path.parent().context("settings path has no parent")?;
        std::fs::create_dir_all(parent).context("create LanBridge settings directory")?;
        let mut temp = tempfile::NamedTempFile::new_in(parent).context("stage settings")?;
        serde_json::to_writer_pretty(temp.as_file_mut(), self)?;
        temp.as_file().sync_all().context("flush settings")?;
        temp.persist(path).context("save LanBridge settings")?;
        Ok(())
    }
}

struct Session {
    stop: Option<oneshot::Sender<()>>,
    ping: mpsc::Sender<Identity>,
    room: Option<(RoomCode, Ipv4Addr)>,
    peers: Vec<net::PeerState>,
    counters: net::Counters,
}

enum UpdateState {
    Checking,
    Current,
    Available(updater::Update),
    Installing(updater::Update, updater::Progress),
    Installed(PathBuf),
    Failed(Option<updater::Update>),
}

pub struct LanBridge {
    settings: Settings,
    tab: server_panel::Tab,
    server: server_panel::Panel,
    editing: Option<Settings>,
    settings_error: Option<String>,
    room_input: String,
    session: Option<Session>,
    runtime: tokio::runtime::Runtime,
    network: (sync::Sender<net::Event>, sync::Receiver<net::Event>),
    updates: (sync::Sender<updater::Event>, sync::Receiver<updater::Event>),
    update_state: UpdateState,
    update_error: Option<String>,
    error: Option<String>,
    copied: Option<Instant>,
    log: VecDeque<(Duration, String)>,
    launched: Instant,
    diagnostics: bool,
    closing: bool,
    allow_close: bool,
    elevated: bool,
}

impl LanBridge {
    pub fn new(cc: &eframe::CreationContext<'_>, runtime: tokio::runtime::Runtime) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG;
        visuals.window_fill = CARD;
        visuals.faint_bg_color = CARD;
        visuals.extreme_bg_color = BG;
        visuals.override_text_color = Some(TEXT);
        visuals.widgets.inactive.bg_fill = CARD;
        visuals.widgets.inactive.weak_bg_fill = CARD;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(31, 35, 44);
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(31, 35, 44);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, MUTED);
        visuals.selection.bg_fill = Color32::from_rgb(27, 63, 75);
        visuals.selection.stroke = Stroke::new(1.0_f32, CYAN);
        cc.egui_ctx.set_visuals(visuals);
        cc.egui_ctx.style_mut(|style| {
            style.spacing.item_spacing = Vec2::new(10.0, 9.0);
            style.spacing.button_padding = Vec2::new(11.0, 7.0);
            style.spacing.interact_size.y = 32.0;
            style.spacing.text_edit_width = 210.0;
            style.spacing.window_margin = Margin::same(20);
        });
        let (settings, error) = match Settings::load() {
            Ok(settings) => (settings, None),
            Err(error) => (Settings::default(), Some(format!("{error:#}"))),
        };
        let mut app = Self {
            settings,
            tab: server_panel::Tab::default(),
            server: server_panel::Panel::default(),
            editing: None,
            settings_error: None,
            room_input: String::new(),
            session: None,
            runtime,
            network: sync::channel(),
            updates: sync::channel(),
            update_state: UpdateState::Checking,
            update_error: None,
            error,
            copied: None,
            log: VecDeque::new(),
            launched: Instant::now(),
            diagnostics: false,
            closing: false,
            allow_close: false,
            elevated: net::platform::elevated(),
        };
        app.check_updates(&cc.egui_ctx);
        app
    }

    fn log(&mut self, message: impl Into<String>) {
        if self.log.len() == 180 {
            self.log.pop_front();
        }
        self.log
            .push_back((self.launched.elapsed(), message.into()));
    }

    fn check_updates(&mut self, ctx: &EguiContext) {
        self.update_state = UpdateState::Checking;
        self.update_error = None;
        updater::check(updater::Events {
            sender: self.updates.0.clone(),
            ctx: ctx.clone(),
        });
    }

    fn install(&mut self, ctx: &EguiContext, update: updater::Update) {
        self.update_error = None;
        self.update_state = UpdateState::Installing(update.clone(), updater::Progress::default());
        updater::install_and_restart(
            update,
            updater::Events {
                sender: self.updates.0.clone(),
                ctx: ctx.clone(),
            },
        );
    }

    fn connect(&mut self, ctx: &EguiContext, intent: RoomIntent) {
        self.error = None;
        if let Err(error) = self.settings.validate() {
            self.settings_error = Some(format!("{error:#}"));
            self.editing = Some(self.settings.clone());
            return;
        }
        let config = net::Connect {
            relay: self.settings.relay.trim().into(),
            relay_key: self.settings.relay_key.trim().into(),
            name: self.settings.name.trim().into(),
            intent,
        };
        let (stop, stop_rx) = oneshot::channel();
        let (ping, ping_rx) = mpsc::channel(24);
        self.session = Some(Session {
            stop: Some(stop),
            ping,
            room: None,
            peers: Vec::new(),
            counters: net::Counters::default(),
        });
        self.runtime.spawn(net::start(
            config,
            net::Events {
                sender: self.network.0.clone(),
                ctx: ctx.clone(),
            },
            stop_rx,
            ping_rx,
        ));
    }

    fn disconnect(&mut self) {
        if let Some(stop) = self
            .session
            .as_mut()
            .and_then(|session| session.stop.take())
        {
            let _ = stop.send(());
        }
    }

    fn drain_events(&mut self, ctx: &EguiContext) {
        while let Ok(event) = self.network.1.try_recv() {
            match event {
                net::Event::Log(message) => self.log(message),
                net::Event::Active { code, ip } => {
                    if let Some(session) = &mut self.session {
                        session.room = Some((code, ip));
                    }
                    self.log(format!("Connected to {code} as {ip}"));
                }
                net::Event::Peers(peers) => {
                    if let Some(session) = &mut self.session {
                        session.peers = peers;
                    }
                }
                net::Event::Counters(counters) => {
                    if let Some(session) = &mut self.session {
                        session.counters = counters;
                    }
                }
                net::Event::Ended(error) => {
                    if let Some(error) = &error {
                        self.log(error.clone());
                    } else {
                        self.log("Disconnected. Virtual adapter closed.");
                    }
                    self.session = None;
                    self.error = error;
                    if self.closing {
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }
        while let Ok(event) = self.updates.1.try_recv() {
            match event {
                updater::Event::Current => self.update_state = UpdateState::Current,
                updater::Event::Available(update) => {
                    self.update_state = UpdateState::Available(update)
                }
                updater::Event::Progress(next) => {
                    if let UpdateState::Installing(_, progress) = &mut self.update_state {
                        *progress = next;
                    }
                }
                updater::Event::Restarting => {
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                updater::Event::Installed(path, error) => {
                    self.update_state = UpdateState::Installed(path);
                    self.update_error = Some(error);
                }
                updater::Event::Failed(error) => {
                    let retry = match &self.update_state {
                        UpdateState::Installing(update, _) => Some(update.clone()),
                        _ => None,
                    };
                    self.update_state = UpdateState::Failed(retry);
                    self.update_error = Some(error);
                }
            }
        }
    }

    fn top(&mut self, ui: &mut Ui, ctx: &EguiContext) {
        ui.horizontal(|ui| {
            mark(ui);
            ui.label(RichText::new("LanBridge").size(22.0).strong());
            badge(ui, VERSION, MUTED);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if gear(ui).on_hover_text("Settings").clicked() {
                    self.editing = Some(self.settings.clone());
                    self.settings_error = None;
                }
                let (label, enabled) = match &self.update_state {
                    UpdateState::Checking => ("Checking…", false),
                    UpdateState::Installing(_, _) => ("Installing…", false),
                    UpdateState::Installed(_) => ("Installed", false),
                    UpdateState::Available(_) => ("Update available", true),
                    _ => ("Check for updates", true),
                };
                if ui.add_enabled(enabled, Button::new(label)).clicked() {
                    self.check_updates(ctx);
                }
            });
        });
    }

    fn update_banner(&mut self, ui: &mut Ui, ctx: &EguiContext) {
        let update = match &self.update_state {
            UpdateState::Available(update) | UpdateState::Installing(update, _) => {
                Some(update.clone())
            }
            UpdateState::Failed(update) => update.clone(),
            _ => None,
        };
        if let Some(update) = update {
            card().show(ui, |ui| {
                ui.label(
                    RichText::new(format!("LanBridge {} is available", update.version))
                        .color(CYAN)
                        .strong(),
                );
                if !update.notes.trim().is_empty() {
                    ScrollArea::vertical()
                        .id_salt("release-notes")
                        .max_height(120.0)
                        .show(ui, |ui| {
                            ui.label(&update.notes);
                        });
                }
                match &self.update_state {
                    UpdateState::Installing(_, progress) => {
                        let value = progress.bytes as f32 / progress.total.max(1) as f32;
                        let label = if progress.bytes > 0 && progress.bytes == progress.total {
                            "Verifying and installing…".into()
                        } else {
                            format!("Downloading · {:.0}%", 100.0 * value)
                        };
                        ui.add(egui::ProgressBar::new(value).text(label));
                    }
                    _ => {
                        let button = ui.add_enabled(
                            self.session.is_none()
                                && !self.server.running()
                                && !self.server.installing(),
                            primary("Install & Restart"),
                        );
                        if self.server.installing() {
                            button.clone().on_disabled_hover_text(
                                "Wait for the server installation to finish",
                            );
                        } else if self.server.running() {
                            button
                                .clone()
                                .on_disabled_hover_text("Stop the Minecraft server first");
                        } else if self.session.is_some() {
                            button
                                .clone()
                                .on_disabled_hover_text("Disconnect from your room first");
                        }
                        if button.clicked() {
                            self.install(ctx, update);
                        }
                    }
                }
                if let Some(error) = &self.update_error {
                    ui.colored_label(RED, error);
                }
            });
        } else {
            if matches!(self.update_state, UpdateState::Current) && self.update_error.is_none() {
                return;
            }
            if let Some(error) = &self.update_error {
                ui.colored_label(AMBER, error);
            }
            if let UpdateState::Installed(path) = &self.update_state {
                if !ui.button("Restart LanBridge").clicked() {
                    return;
                }
                match updater::restart(path) {
                    Ok(()) => {
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(error) => self.update_error = Some(format!("{error:#}")),
                }
            }
        }
    }

    fn privilege_notice(&mut self, ui: &mut Ui, ctx: &EguiContext) {
        if self.elevated || self.session.is_some() {
            return;
        }
        #[cfg(windows)]
        card().show(ui, |ui| {
            ui.colored_label(
                AMBER,
                "Administrator access is required for the virtual adapter.",
            );
            if ui
                .add_enabled(
                    !self.server.running() && !self.server.installing(),
                    Button::new("Relaunch as administrator"),
                )
                .on_disabled_hover_text("Stop the Minecraft server first")
                .clicked()
            {
                match net::platform::request_elevation() {
                    Ok(()) => {
                        self.allow_close = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(error) => self.error = Some(format!("{error:#}")),
                }
            }
        });
        #[cfg(target_os = "macos")]
        ui.colored_label(
            MUTED,
            "macOS will ask for administrator approval when the virtual adapter starts.",
        );
        #[cfg(not(any(windows, target_os = "macos")))]
        ui.colored_label(AMBER, "Run as root to exercise the TUN adapter on Linux.");
        #[cfg(not(windows))]
        let _ = ctx;
    }

    fn lobby_cards(&mut self, ui: &mut Ui, ctx: &EguiContext) {
        let enabled = (self.elevated || cfg!(target_os = "macos"))
            && !matches!(
                &self.update_state,
                UpdateState::Installing(_, _) | UpdateState::Installed(_)
            );
        let show_card = |ui: &mut Ui, app: &mut Self, host: bool| {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(148.0);
                room_icon(ui, host);
                ui.label(
                    RichText::new(if host { "Create Room" } else { "Join Room" })
                        .size(20.0)
                        .strong(),
                );
                if host {
                    ui.label(
                        RichText::new("Start a virtual LAN and share its room code.").color(MUTED),
                    );
                    ui.add_space(6.0);
                    if ui
                        .add_enabled(
                            enabled,
                            primary("Create Room").min_size(Vec2::new(132.0, 38.0)),
                        )
                        .clicked()
                    {
                        app.connect(ctx, RoomIntent::Create);
                    }
                } else {
                    ui.label(RichText::new("Enter a room code from your host.").color(MUTED));
                    ui.horizontal(|ui| {
                        let field = ui.add(
                            TextEdit::singleline(&mut app.room_input)
                                .hint_text("K9X-4M2")
                                .desired_width(122.0)
                                .font(egui::TextStyle::Monospace)
                                .char_limit(20),
                        );
                        let enter = field.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter));
                        if ui.add_enabled(enabled, Button::new("Connect")).clicked()
                            || (enabled && enter)
                        {
                            match app.room_input.parse() {
                                Ok(code) => app.connect(ctx, RoomIntent::Join(code)),
                                Err(error) => app.error = Some(format!("{error}")),
                            }
                        }
                    });
                }
            });
        };
        if ui.available_width() >= 640.0 {
            ui.columns(2, |columns| {
                show_card(&mut columns[0], self, true);
                show_card(&mut columns[1], self, false);
            });
        } else {
            show_card(ui, self, true);
            show_card(ui, self, false);
        }
    }

    fn room(&mut self, ui: &mut Ui, ctx: &EguiContext) {
        let Some(session) = &self.session else { return };
        let room = session.room;
        let running = session.stop.is_some();
        let peers = session.peers.clone();
        let ping = session.ping.clone();

        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                if let Some((code, _ip)) = room {
                    badge(ui, "CONNECTED", GREEN);
                    ui.label(
                        RichText::new(code.to_string())
                            .size(24.0)
                            .monospace()
                            .strong(),
                    );
                    if ui.button("Copy code").clicked() {
                        ctx.copy_text(code.to_string());
                        self.copied = Some(Instant::now());
                    }
                } else {
                    ui.spinner();
                    ui.label(RichText::new("Connecting to room").strong());
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if power(ui, running).clicked() && running {
                        self.disconnect();
                    }
                    ui.label(
                        RichText::new(if running {
                            if room.is_some() {
                                "Disconnect"
                            } else {
                                "Cancel"
                            }
                        } else {
                            "Disconnecting…"
                        })
                        .color(MUTED),
                    );
                });
            });
            if let Some((_, ip)) = room {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Your virtual IP").color(MUTED));
                    ui.label(
                        RichText::new(ip.to_string())
                            .color(CYAN)
                            .monospace()
                            .size(17.0),
                    );
                    if ui.button("Copy IP").clicked() {
                        ctx.copy_text(ip.to_string());
                        self.copied = Some(Instant::now());
                    }
                    if self
                        .copied
                        .is_some_and(|time| time.elapsed() < Duration::from_secs(2))
                    {
                        ui.colored_label(CYAN, "Copied");
                        ctx.request_repaint_after(Duration::from_secs(2));
                    }
                });
            }
        });

        if room.is_some() {
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Connected players").size(19.0).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        badge(ui, &format!("{} / 8", peers.len() + 1), MUTED);
                    });
                });
                ui.separator();
                if peers.is_empty() {
                    ui.colored_label(MUTED, "Share the room code to invite friends.");
                }
                for peer in peers {
                    peer_row(ui, &peer, &ping);
                }
            });
        }
    }

    fn diagnostics(&mut self, ui: &mut Ui) {
        let counters = self
            .session
            .as_ref()
            .map(|session| session.counters)
            .unwrap_or_default();
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let marker = if self.diagnostics { "−" } else { "+" };
                if ui.button(format!("{marker}  Diagnostics")).clicked() {
                    self.diagnostics = !self.diagnostics;
                }
                if self.session.is_some() {
                    ui.label(
                        RichText::new(format!(
                            "TX {}   RX {}   Discovery {}   Dropped {}",
                            counters.sent, counters.received, counters.discovery, counters.dropped
                        ))
                        .small()
                        .monospace()
                        .color(MUTED),
                    );
                }
            });
            if self.diagnostics {
                ui.separator();
                ScrollArea::vertical()
                    .id_salt("network-log")
                    .max_height(190.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if self.log.is_empty() {
                            ui.colored_label(
                                MUTED,
                                "Network events appear here when a room starts.",
                            );
                        }
                        for (elapsed, line) in &self.log {
                            ui.label(
                                RichText::new(format!(
                                    "{:02}:{:02}  {line}",
                                    elapsed.as_secs() / 60,
                                    elapsed.as_secs() % 60
                                ))
                                .small()
                                .monospace()
                                .color(MUTED),
                            );
                        }
                    });
            }
        });
    }

    fn settings_window(&mut self, ctx: &EguiContext) {
        let Some(edit) = self.editing.as_mut() else {
            return;
        };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_min_width(390.0);
                ui.label("Player nickname");
                ui.add(TextEdit::singleline(&mut edit.name).desired_width(f32::INFINITY));
                ui.label("Relay server address");
                ui.add(
                    TextEdit::singleline(&mut edit.relay)
                        .hint_text("wss://lanbridge-relay.example.workers.dev/relay")
                        .desired_width(f32::INFINITY),
                );
                ui.label("Relay public key");
                ui.add(
                    TextEdit::singleline(&mut edit.relay_key)
                        .hint_text("64-character hex key from the relay operator")
                        .desired_width(f32::INFINITY)
                        .font(egui::TextStyle::Monospace),
                );
                if self.session.is_some() {
                    ui.colored_label(MUTED, "Changes apply the next time you connect.");
                }
                if let Some(error) = &self.settings_error {
                    ui.colored_label(RED, error);
                }
                ui.add_space(7.0);
                ui.horizontal(|ui| {
                    save = ui.add(primary("Save settings")).clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            });
        if save {
            match edit.save() {
                Ok(()) => {
                    self.settings = edit.clone();
                    self.editing = None;
                    self.settings_error = None;
                }
                Err(error) => self.settings_error = Some(format!("{error:#}")),
            }
        } else if cancel || !open {
            self.editing = None;
            self.settings_error = None;
        }
    }
}

impl eframe::App for LanBridge {
    fn update(&mut self, ctx: &EguiContext, _: &mut eframe::Frame) {
        self.drain_events(ctx);
        self.server.poll(ctx, &self.runtime);
        if ctx.input(|input| input.viewport().close_requested()) && self.server.running() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.tab = server_panel::Tab::Server;
            self.server.require_stop();
        }

        if ctx.input(|input| input.viewport().close_requested())
            && !self.allow_close
            && !self.server.running()
            && self.session.is_some()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.closing = true;
            self.disconnect();
        }
        egui::TopBottomPanel::top("top")
            .frame(
                Frame::new()
                    .fill(CARD)
                    .inner_margin(Margin::symmetric(24, 11)),
            )
            .show(ctx, |ui| {
                self.top(ui, ctx);
            });
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(25, 22)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .selectable_label(
                            matches!(self.tab, server_panel::Tab::Lobby),
                            "Game Lobby",
                        )
                        .clicked()
                    {
                        self.tab = server_panel::Tab::Lobby;
                    }
                    if ui
                        .selectable_label(
                            matches!(self.tab, server_panel::Tab::Server),
                            "Server Management",
                        )
                        .clicked()
                    {
                        self.tab = server_panel::Tab::Server;
                    }
                });
                ui.separator();
                if matches!(self.tab, server_panel::Tab::Server) {
                    let updating = matches!(
                        self.update_state,
                        UpdateState::Installing(_, _) | UpdateState::Installed(_)
                    );
                    ScrollArea::vertical()
                        .id_salt("server-management")
                        .show(ui, |ui| {
                            self.server.show(ui, ctx, &self.runtime, updating);
                        });
                    return;
                }
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(if self.session.is_some() {
                                    "Virtual LAN"
                                } else {
                                    "Game lobby"
                                })
                                .size(33.0)
                                .strong(),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if let Some(session) = &self.session {
                                    badge(
                                        ui,
                                        if session.room.is_some() {
                                            "ROOM ACTIVE"
                                        } else {
                                            "CONNECTING"
                                        },
                                        CYAN,
                                    );
                                } else {
                                    badge(ui, "OFFLINE", MUTED);
                                }
                            });
                        });
                        ui.add_space(5.0);
                        self.update_banner(ui, ctx);
                        self.privilege_notice(ui, ctx);
                        if let Some(error) = &self.error {
                            ui.colored_label(RED, error);
                        }
                        if self.session.is_some() {
                            self.room(ui, ctx);
                        } else {
                            self.lobby_cards(ui, ctx);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Relay").color(MUTED));
                                let configured = !self.settings.relay.trim().is_empty();
                                ui.label(
                                    RichText::new(if configured {
                                        self.settings.relay.as_str()
                                    } else {
                                        "Set an address and public key"
                                    })
                                    .monospace()
                                    .color(if configured {
                                        TEXT
                                    } else {
                                        AMBER
                                    }),
                                );
                                if ui.small_button("Settings").clicked() {
                                    self.editing = Some(self.settings.clone());
                                    self.settings_error = None;
                                }
                            });
                        }
                        ui.add_space(5.0);
                        self.diagnostics(ui);
                    });
            });
        self.settings_window(ctx);
    }
}

fn card() -> Frame {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(12)
        .inner_margin(Margin::same(16))
}

fn primary(text: &str) -> Button<'_> {
    Button::new(RichText::new(text).strong().color(BG))
        .fill(CYAN)
        .stroke(Stroke::NONE)
}

fn badge(ui: &mut Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(color.gamma_multiply(0.14))
        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.35)))
        .corner_radius(5)
        .inner_margin(Margin::symmetric(7, 3))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .color(color)
                    .monospace()
                    .size(11.0)
                    .strong(),
            );
        });
}

fn mark(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        8.0,
        CYAN.gamma_multiply(0.15),
        Stroke::new(1.0_f32, CYAN.gamma_multiply(0.55)),
        StrokeKind::Inside,
    );
    let c = rect.center();
    let nodes = [
        c + Vec2::new(-8.0, 4.0),
        c + Vec2::new(0.0, -7.0),
        c + Vec2::new(8.0, 4.0),
    ];
    painter.line_segment([nodes[0], nodes[1]], Stroke::new(1.5_f32, CYAN));
    painter.line_segment([nodes[1], nodes[2]], Stroke::new(1.5_f32, CYAN));
    for p in nodes {
        painter.circle_filled(p, 2.6, CYAN);
    }
}

fn room_icon(ui: &mut Ui, host: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 7.0, CYAN.gamma_multiply(0.11));
    let c = rect.center();
    let s = Stroke::new(1.7_f32, CYAN);
    if host {
        painter.rect_stroke(
            Rect::from_center_size(c, Vec2::splat(16.0)),
            3.0,
            s,
            StrokeKind::Inside,
        );
        painter.line_segment([c - Vec2::new(4.0, 0.0), c + Vec2::new(4.0, 0.0)], s);
        painter.line_segment([c - Vec2::new(0.0, 4.0), c + Vec2::new(0.0, 4.0)], s);
    } else {
        let from = c + Vec2::new(-8.0, 0.0);
        let to = c + Vec2::new(7.0, 0.0);
        painter.line_segment([from, to], s);
        painter.line_segment([to, to + Vec2::new(-5.0, -5.0)], s);
        painter.line_segment([to, to + Vec2::new(-5.0, 5.0)], s);
    }
}

fn gear(ui: &mut Ui) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Settings"));
    if response.hovered() {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    painter.rect(
        rect,
        6.0,
        CARD,
        Stroke::new(1.0_f32, BORDER),
        StrokeKind::Inside,
    );
    let c = rect.center();
    let s = Stroke::new(1.5_f32, if response.hovered() { CYAN } else { MUTED });
    painter.circle_stroke(c, 6.0, s);
    painter.circle_stroke(c, 2.2, s);
    for step in 0..8 {
        let angle = (step as f32) * std::f32::consts::TAU / 8.0;
        let dir = Vec2::angled(angle);
        painter.line_segment([c + dir * 6.0, c + dir * 8.5], s);
    }
    response
}

fn power(ui: &mut Ui, on: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(65.0, 30.0), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, on, "Disconnect"));
    let painter = ui.painter();
    let color = if on { CYAN } else { MUTED };
    painter.rect(
        rect,
        15.0,
        color.gamma_multiply(0.18),
        Stroke::new(1.0_f32, color.gamma_multiply(0.45)),
        StrokeKind::Inside,
    );
    let knob = if on {
        rect.right() - 15.0
    } else {
        rect.left() + 15.0
    };
    let c = egui::pos2(knob, rect.center().y);
    painter.circle_filled(c, 11.0, color);
    let dark = Stroke::new(1.4_f32, BG);
    let arc: Vec<_> = (0..=14)
        .map(|step| {
            let angle = -0.85 + step as f32 / 14.0 * (std::f32::consts::TAU - 1.45);
            c + Vec2::new(angle.cos(), angle.sin()) * 5.0
        })
        .collect();
    painter.add(egui::Shape::line(arc, dark));
    painter.line_segment([c + Vec2::new(0.0, -6.0), c], dark);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn peer_row(ui: &mut Ui, peer: &net::PeerState, ping: &mpsc::Sender<Identity>) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new(&peer.info.name).strong());
            ui.label(
                RichText::new(virtual_ip(peer.info.slot).to_string())
                    .monospace()
                    .small()
                    .color(MUTED),
            );
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button("Ping Test").clicked() {
                let _ = ping.try_send(peer.info.id);
            }
            let latency = peer
                .ping
                .map_or_else(|| "—".into(), |ms| format!("{ms} ms"));
            ui.label(RichText::new(latency).monospace().color(MUTED));
            let (label, color) = match peer.mode {
                net::Mode::Direct => ("P2P", GREEN),
                net::Mode::Relayed => ("RELAY", AMBER),
                net::Mode::Probing => ("PROBING", CYAN),
            };
            badge(ui, label, color);
        });
    });
}

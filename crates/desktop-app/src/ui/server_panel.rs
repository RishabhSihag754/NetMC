mod addons;
mod install_panel;

use super::{card, primary, EguiContext, RichText, ScrollArea, TextEdit, Ui, MUTED, RED};
use crate::server::{
    self,
    installer::{jar_status, JarStatus},
    Server,
};
use eframe::egui::{self, Button};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

#[derive(Default)]
pub(super) enum Tab {
    #[default]
    Lobby,
    Server,
}

pub(super) struct Panel {
    folder: Option<PathBuf>,
    jar: Option<JarStatus>,
    installer: install_panel::InstallPanel,
    addons: addons::Addons,
    picking: Option<oneshot::Receiver<Option<PathBuf>>>,
    memory: u32,
    command: String,
    server: Option<Server>,
    output: Arc<Mutex<VecDeque<String>>>,
    error: Option<String>,
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            folder: None,
            jar: None,
            installer: install_panel::InstallPanel::default(),
            addons: addons::Addons::default(),
            picking: None,
            memory: 2048,
            command: String::new(),
            server: None,
            output: Arc::default(),
            error: None,
        }
    }
}

impl Panel {
    pub fn require_stop(&mut self) {
        self.error = Some("Stop the Minecraft server before closing LanBridge.".into());
    }

    pub fn running(&self) -> bool {
        self.server.is_some()
    }

    pub fn installing(&self) -> bool {
        self.installer.busy() || self.addons.busy()
    }

    fn check_folder(&mut self, ctx: &EguiContext, runtime: &tokio::runtime::Runtime) {
        let Some(folder) = &self.folder else { return };
        match jar_status(folder) {
            Ok(status) => {
                if matches!(status, JarStatus::Missing)
                    && !matches!(self.jar, Some(JarStatus::Missing))
                {
                    self.installer.reset(ctx, runtime);
                }
                if matches!(status, JarStatus::Ready) && !matches!(self.jar, Some(JarStatus::Ready))
                {
                    self.addons.reset(folder);
                }
                self.jar = Some(status);
                self.error = None;
            }
            Err(error) => {
                self.jar = None;
                self.error = Some(format!("{error:#}"));
            }
        }
    }

    pub fn poll(&mut self, ctx: &EguiContext, runtime: &tokio::runtime::Runtime) {
        if let Some(folder) = self.addons.poll() {
            self.folder = Some(folder);
            self.jar = Some(JarStatus::Ready);
            self.error = None;
        }
        if self.installer.poll() {
            self.check_folder(ctx, runtime);
        }
        if let Some(picking) = &mut self.picking {
            match picking.try_recv() {
                Ok(folder) => {
                    self.picking = None;
                    if let Some(folder) = folder {
                        self.folder = Some(folder);
                        self.jar = None;
                        self.check_folder(ctx, runtime);
                    }
                }
                Err(oneshot::error::TryRecvError::Closed) => self.picking = None,
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if let Some(result) = self.server.as_mut().and_then(Server::completion) {
            self.server = None;
            self.error = result.err().map(|error| format!("{error:#}"));
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctx: &EguiContext,
        runtime: &tokio::runtime::Runtime,
        updating: bool,
    ) {
        ui.label(RichText::new("Server Management").size(33.0).strong());
        let idle = !self.running() && self.picking.is_none() && !self.installing() && !updating;
        card().show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(idle, Button::new("Select server folder"))
                    .clicked()
                {
                    let (send, receive) = oneshot::channel();
                    self.picking = Some(receive);
                    let ctx = ctx.clone();
                    runtime.spawn(async move {
                        let _ = send.send(server::pick_folder().await);
                        ctx.request_repaint();
                    });
                }
                ui.label("RAM limit");
                ui.add_enabled(
                    idle,
                    egui::DragValue::new(&mut self.memory)
                        .range(256..=131_072)
                        .suffix(" MiB"),
                );
                if ui
                    .add_enabled(
                        idle && matches!(self.jar, Some(JarStatus::Ready)),
                        primary("Start Server"),
                    )
                    .clicked()
                {
                    if let Some(folder) = self.folder.clone() {
                        self.check_folder(ctx, runtime);
                        if !matches!(self.jar, Some(JarStatus::Ready)) {
                            return;
                        }
                        let server = Server::start(runtime, folder, self.memory, ctx.clone());
                        self.output = server.output();
                        self.server = Some(server);
                        self.command.clear();
                        self.error = None;
                    }
                }
                if let Some(server) = &self.server {
                    if ui.button("Stop Server").clicked() {
                        self.error = server
                            .submit("stop")
                            .err()
                            .map(|error| format!("{error:#}"));
                    }
                }
            });
            let path = self
                .folder
                .as_ref()
                .map(|folder| folder.display().to_string());
            ui.colored_label(
                MUTED,
                path.as_deref()
                    .unwrap_or("Select a folder containing server.jar"),
            );
        });
        if let Some(folder) = &self.folder {
            if matches!(self.jar, Some(JarStatus::Missing)) {
                self.installer.show(ui, ctx, runtime, folder, updating);
            }
            if !matches!(self.jar, Some(JarStatus::Ready))
                && ui
                    .add_enabled(idle, Button::new("Recheck folder"))
                    .clicked()
            {
                self.check_folder(ctx, runtime);
            }
        }
        if let Some(folder) = &self.folder {
            if matches!(self.jar, Some(JarStatus::Ready)) {
                self.addons.show(ui, ctx, runtime, folder, idle);
            }
        }
        if let Some(error) = &self.error {
            ui.colored_label(RED, error);
        }
        card().show(ui, |ui| {
            ui.label(RichText::new("Console").strong());
            let height = (ui.available_height() - 62.0).max(210.0);
            let output = self
                .output
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            ScrollArea::both()
                .id_salt("minecraft-console")
                .stick_to_bottom(true)
                .max_height(height)
                .auto_shrink([false, false])
                .show_rows(ui, 17.0, output.len(), |ui, rows| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for index in rows {
                        ui.add(
                            egui::Label::new(RichText::new(&output[index]).monospace())
                                .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    }
                });
            drop(output);
            ui.horizontal(|ui| {
                let field = ui.add_enabled(
                    self.running(),
                    TextEdit::singleline(&mut self.command)
                        .hint_text("Enter a Minecraft command")
                        .font(egui::TextStyle::Monospace)
                        .desired_width((ui.available_width() - 78.0).max(120.0)),
                );
                let enter =
                    field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                let send = ui
                    .add_enabled(
                        self.running() && !self.command.trim().is_empty(),
                        Button::new("Send"),
                    )
                    .clicked();
                if send || enter {
                    if let Some(server) = &self.server {
                        match server.submit(&self.command) {
                            Ok(()) => {
                                self.command.clear();
                                self.error = None;
                            }
                            Err(error) => self.error = Some(format!("{error:#}")),
                        }
                        field.request_focus();
                    }
                }
            });
        });
    }
}

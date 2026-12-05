use super::{card, primary, EguiContext, RichText, TextEdit, Ui, MUTED, RED};
use crate::server::{
    environment::{self, Flavor, ServerInfo},
    hangar,
};
use anyhow::Result;
use eframe::egui;
use std::{
    future::Future,
    path::{Path, PathBuf},
};
use tokio::sync::oneshot;

enum Change {
    Copied(PathBuf),
    Projects(Vec<hangar::Project>),
    Releases(Vec<hangar::Plugin>),
    Installed(String),
    Cancelled,
}

pub(super) struct Addons {
    info: Option<ServerInfo>,
    version: String,
    target: Flavor,
    receiver: Option<oneshot::Receiver<Result<Change>>>,
    status: Option<String>,
    error: Option<String>,
    search: String,
    projects: Vec<hangar::Project>,
    releases: Vec<hangar::Plugin>,
    selected: usize,
}

impl Default for Addons {
    fn default() -> Self {
        Self {
            info: None,
            version: String::new(),
            target: Flavor::Paper,
            receiver: None,
            status: None,
            error: None,
            search: String::new(),
            projects: Vec::new(),
            releases: Vec::new(),
            selected: 0,
        }
    }
}

impl Addons {
    pub fn reset(&mut self, folder: &Path) {
        *self = Self::default();
        self.inspect(folder);
    }

    fn inspect(&mut self, folder: &Path) {
        match environment::inspect(&folder.join("server.jar")) {
            Ok(info) => {
                self.target = if info.flavor == Flavor::Paper {
                    Flavor::Vanilla
                } else {
                    Flavor::Paper
                };
                self.version = info.version.clone().unwrap_or_default();
                self.info = Some(info);
                self.error = None;
            }
            Err(error) => self.error = Some(format!("{error:#}")),
        }
    }

    pub fn busy(&self) -> bool {
        self.receiver.is_some()
    }

    pub fn poll(&mut self) -> Option<PathBuf> {
        let receiver = self.receiver.as_mut()?;
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(error) => Err(error.into()),
        };
        self.receiver = None;
        self.status = None;
        match result {
            Ok(Change::Copied(folder)) => {
                self.reset(&folder);
                self.status =
                    Some("Switched to the copied server. The original folder is intact.".into());
                return Some(folder);
            }
            Ok(Change::Projects(projects)) => {
                if projects.is_empty() {
                    self.status = Some("No matching Hangar projects.".into());
                }
                self.projects = projects;
            }
            Ok(Change::Releases(releases)) => {
                if releases.is_empty() {
                    self.status =
                        Some("No Hangar-hosted builds for this Minecraft version.".into());
                }
                self.releases = releases;
                self.selected = 0;
            }
            Ok(Change::Installed(name)) => {
                self.status = Some(format!("Installed {name}. Start the server to load it."))
            }
            Ok(Change::Cancelled) => {}
            Err(error) => self.error = Some(format!("{error:#}")),
        }
        None
    }

    fn launch(
        &mut self,
        message: &str,
        ctx: &EguiContext,
        runtime: &tokio::runtime::Runtime,
        future: impl Future<Output = Result<Change>> + Send + 'static,
    ) {
        let (send, receive) = oneshot::channel();
        self.receiver = Some(receive);
        self.error = None;
        self.status = Some(message.into());
        let ctx = ctx.clone();
        runtime.spawn(async move {
            let _ = send.send(future.await);
            ctx.request_repaint();
        });
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctx: &EguiContext,
        runtime: &tokio::runtime::Runtime,
        folder: &Path,
        enabled: bool,
    ) {
        let enabled = enabled && !self.busy();
        card().show(ui, |ui| {
            ui.label(RichText::new("Server environment").strong());
            let Some(info) = &self.info else {
                if let Some(error) = &self.error {
                    ui.colored_label(MUTED, error);
                }
                if ui.add_enabled(enabled, egui::Button::new("Detect server type")).clicked() {
                    self.inspect(folder);
                }
                return;
            };
            let current = info.flavor;
            let inferred = info.version.is_some();
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Current server · {}", current.label()));
                ui.label("Minecraft version");
                let changed = ui.add_enabled(enabled && !inferred, TextEdit::singleline(&mut self.version)
                    .desired_width(90.0).char_limit(24).hint_text("1.21.11")).changed();
                if changed {
                    self.releases.clear();
                    self.status = None;
                }
                ui.add_enabled_ui(enabled, |ui| {
                    egui::ComboBox::from_id_salt("switch-flavor").selected_text(self.target.label()).show_ui(ui, |ui| {
                        for flavor in Flavor::ALL.into_iter().filter(|flavor| *flavor != current) {
                            ui.selectable_value(&mut self.target, flavor, flavor.label());
                        }
                    });
                });
                if ui.add_enabled(enabled && environment::valid_version(&self.version), primary("Switch in a copy")).clicked() {
                    let target = self.target;
                    let folder = folder.to_owned();
                    let version = self.version.clone();
                    let ui_ctx = ctx.clone();
                    self.launch("Preparing the server copy…", ctx, runtime, async move {
                        let jar = if target == Flavor::Spigot {
                            let Some(jar) = crate::server::pick_jar().await else { return Ok(Change::Cancelled) };
                            Some(jar)
                        } else {
                            None
                        };
                        environment::switch(folder, target, version, jar, ui_ctx).await.map(Change::Copied)
                    });
                }
            });
            ui.colored_label(MUTED, "Stop the server before switching. LanBridge copies your world and settings to a new folder using the same Minecraft version.");
            if self.target == Flavor::Spigot {
                ui.colored_label(MUTED, "Select an existing Spigot JAR for that Minecraft version.");
            }
        });
        if let Some(flavor) = self
            .info
            .as_ref()
            .map(|info| info.flavor)
            .filter(|flavor| flavor.supports_plugins())
        {
            card().show(ui, |ui| {
                ui.label(RichText::new("Hangar plugins").strong());
                ui.horizontal_wrapped(|ui| {
                    let input = ui.add_enabled(enabled, TextEdit::singleline(&mut self.search).char_limit(100).hint_text("Plugin name"));
                    let enter = input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    if enabled && !self.search.trim().is_empty() && (ui.button("Search Hangar").clicked() || enter) {
                        let query = self.search.clone();
                        self.projects.clear();
                        self.releases.clear();
                        self.launch("Searching Hangar…", ctx, runtime, async move { hangar::search(&query).await.map(Change::Projects) });
                    }
                });
                let version_valid = environment::valid_version(&self.version);
                if !version_valid {
                    ui.colored_label(MUTED, "Enter your exact Minecraft version above to see matching plugin builds.");
                }
                let mut chosen = None;
                egui::ScrollArea::vertical().id_salt("hangar-projects").max_height(150.0).show(ui, |ui| {
                    for project in &self.projects {
                        if ui.add_enabled(enabled && version_valid, egui::Button::new(format!("{} · {}", project.name, project.owner()))).clicked() {
                            chosen = Some(project.clone());
                        }
                    }
                });
                if let Some(project) = chosen {
                    self.releases.clear();
                    let version = self.version.clone();
                    self.launch("Checking plugin versions…", ctx, runtime, async move {
                        hangar::releases(&project, &version).await.map(Change::Releases)
                    });
                }
                if let Some(plugin) = self.releases.get(self.selected) {
                    let selected = plugin.release.clone();
                    ui.horizontal_wrapped(|ui| {
                        ui.add_enabled_ui(enabled, |ui| {
                            egui::ComboBox::from_id_salt("hangar-plugin-version").selected_text(selected).show_ui(ui, |ui| {
                                for (index, plugin) in self.releases.iter().enumerate() {
                                    ui.selectable_value(&mut self.selected, index, &plugin.release);
                                }
                            });
                        });
                        if ui.add_enabled(enabled, primary("Install Plugin")).clicked() {
                            let plugin = self.releases[self.selected].clone();
                            let folder = folder.to_owned();
                            let ui_ctx = ctx.clone();
                            self.launch("Downloading plugin…", ctx, runtime, async move {
                                hangar::install(&folder, flavor, plugin, ui_ctx).await.map(Change::Installed)
                            });
                        }
                    });
                }
                if flavor == Flavor::Spigot {
                    ui.colored_label(MUTED, "Choose builds that the plugin author lists as Spigot-compatible. Hangar also lists Paper-only plugins.");
                }
            });
        }
        if let Some(status) = &self.status {
            ui.label(status);
        }
        if self.info.is_some() {
            if let Some(error) = &self.error {
                ui.colored_label(RED, error);
            }
        }
    }
}

use super::{card, primary, EguiContext, RichText, Ui, MUTED, RED};
use crate::server::installer::{self, Kind, Progress, Version};
use eframe::egui;
use std::path::Path;
use tokio::sync::{oneshot, watch};

pub(super) struct InstallPanel {
    kind: Kind,
    versions: Vec<Version>,
    selected: usize,
    load: Option<oneshot::Receiver<anyhow::Result<Vec<Version>>>>,
    installed: Option<oneshot::Receiver<anyhow::Result<()>>>,
    progress: Option<watch::Receiver<Progress>>,
    error: Option<String>,
}

impl Default for InstallPanel {
    fn default() -> Self {
        Self {
            kind: Kind::Vanilla,
            versions: Vec::new(),
            selected: 0,
            load: None,
            installed: None,
            progress: None,
            error: None,
        }
    }
}

impl InstallPanel {
    pub fn busy(&self) -> bool {
        self.installed.is_some()
    }

    pub fn reset(&mut self, ctx: &EguiContext, runtime: &tokio::runtime::Runtime) {
        *self = Self::default();
        self.load(ctx, runtime);
    }

    pub fn poll(&mut self) -> bool {
        if let Some(load) = &mut self.load {
            match load.try_recv() {
                Ok(Ok(versions)) => {
                    self.load = None;
                    self.versions = versions;
                    self.selected = 0;
                }
                Ok(Err(error)) => {
                    self.load = None;
                    self.error = Some(format!(
                        "Could not load {} versions. {error:#}",
                        self.kind.label()
                    ));
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.load = None;
                    self.error = Some("Version lookup stopped unexpectedly".into());
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        if let Some(installed) = &mut self.installed {
            match installed.try_recv() {
                Ok(result) => {
                    self.installed = None;
                    self.progress = None;
                    match result {
                        Ok(()) => return true,
                        Err(error) => {
                            self.error = Some(format!(
                                "Could not install {}. {error:#}",
                                self.kind.label()
                            ))
                        }
                    }
                }
                Err(oneshot::error::TryRecvError::Closed) => {
                    self.installed = None;
                    self.progress = None;
                    self.error = Some("Server installer stopped unexpectedly".into());
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
        }
        false
    }

    fn load(&mut self, ctx: &EguiContext, runtime: &tokio::runtime::Runtime) {
        self.versions.clear();
        self.error = None;
        let (send, receive) = oneshot::channel();
        self.load = Some(receive);
        let ctx = ctx.clone();
        let kind = self.kind;
        runtime.spawn(async move {
            let _ = send.send(installer::versions(kind).await);
            ctx.request_repaint();
        });
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctx: &EguiContext,
        runtime: &tokio::runtime::Runtime,
        folder: &Path,
        updating: bool,
    ) {
        card().show(ui, |ui| {
            ui.label(RichText::new("Install a Minecraft server").strong());
            ui.colored_label(MUTED, "This folder has no server.jar.");
            ui.horizontal_wrapped(|ui| {
                let before = self.kind;
                let enabled = !self.busy() && !updating;
                ui.add_enabled_ui(enabled, |ui| {
                    egui::ComboBox::from_id_salt("server-kind")
                        .selected_text(self.kind.label())
                        .show_ui(ui, |ui| {
                            for kind in Kind::ALL {
                                ui.selectable_value(&mut self.kind, kind, kind.label());
                            }
                        });
                });
                if self.kind != before {
                    self.load(ctx, runtime);
                }
                if self.load.is_some() {
                    ui.spinner();
                    ui.label("Loading versions…");
                } else if !self.versions.is_empty() {
                    let version = &self.versions[self.selected];
                    ui.add_enabled_ui(enabled, |ui| {
                        egui::ComboBox::from_id_salt("server-version")
                            .selected_text(&version.label)
                            .height(260.0)
                            .show_ui(ui, |ui| {
                                for (index, version) in self.versions.iter().enumerate() {
                                    ui.selectable_value(&mut self.selected, index, &version.label);
                                }
                            });
                    });
                }
                if ui
                    .add_enabled(
                        enabled && !self.versions.is_empty(),
                        primary("Download Server"),
                    )
                    .clicked()
                {
                    let (send, receive) = oneshot::channel();
                    self.installed = Some(receive);
                    self.error = None;
                    let (update, progress) = watch::channel(Progress::Finding);
                    self.progress = Some(progress);
                    let folder = folder.to_owned();
                    let kind = self.kind;
                    let version = self.versions[self.selected].clone();
                    let ctx = ctx.clone();
                    runtime.spawn(async move {
                        let result =
                            installer::install(kind, version, &folder, update, ctx.clone()).await;
                        let _ = send.send(result);
                        ctx.request_repaint();
                    });
                }
                if self.load.is_none()
                    && self.versions.is_empty()
                    && ui
                        .add_enabled(enabled, egui::Button::new("Retry version lookup"))
                        .clicked()
                {
                    self.load(ctx, runtime);
                }
            });
            if let Some(progress) = &self.progress {
                match *progress.borrow() {
                    Progress::Finding => {
                        ui.label("Finding the official server download…");
                    }
                    Progress::Downloading {
                        received,
                        total: Some(total),
                    } => {
                        ui.add(
                            egui::ProgressBar::new(received as f32 / total as f32)
                                .show_percentage()
                                .text("Downloading"),
                        );
                    }
                    Progress::Downloading {
                        received,
                        total: None,
                    } => {
                        ui.label(format!(
                            "Downloaded {:.1} MiB",
                            received as f64 / 1_048_576.0
                        ));
                    }
                }
            }
            if let Some(error) = &self.error {
                ui.colored_label(RED, error);
            }
        });
    }
}

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod net;
mod server;
mod ui;
mod updater;

use anyhow::{anyhow, Context, Result};
use eframe::egui;

fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("lanbridge-net")
        .build()
        .context("start LanBridge async runtime")?;

    #[cfg(target_os = "macos")]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().as_deref() == Some(std::ffi::OsStr::new("--tun-helper")) {
            let path = std::path::PathBuf::from(args.next().context("missing TUN helper socket")?);
            let slot = args
                .next()
                .and_then(|arg| arg.to_str()?.parse().ok())
                .context("missing TUN helper slot")?;
            let user = args
                .next()
                .and_then(|arg| arg.to_str()?.parse().ok())
                .context("missing TUN helper user")?;
            return runtime.block_on(net::run_helper(&path, slot, user));
        }
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([930.0, 730.0])
            .with_min_inner_size([620.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "LanBridge",
        options,
        Box::new(move |cc| Ok(Box::new(ui::LanBridge::new(cc, runtime)))),
    )
    .map_err(|error| anyhow!("run LanBridge desktop: {error}"))
}

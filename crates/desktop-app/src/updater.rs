#[cfg(target_os = "macos")]
mod macos;

use anyhow::{ensure, Context, Result};
use eframe::egui;
use reqwest::blocking::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

pub const GITHUB_OWNER: &str = match option_env!("LANBRIDGE_GITHUB_OWNER") {
    Some(owner) => owner,
    None => "RishabhSihag754",
};
pub const GITHUB_REPO: &str = match option_env!("LANBRIDGE_GITHUB_REPO") {
    Some(repo) => repo,
    None => "NetMC",
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const USER_AGENT: &str = concat!("LanBridge/", env!("CARGO_PKG_VERSION"));
const MAX_ARCHIVE: u64 = 128 * 1024 * 1024;

#[derive(Clone)]
pub struct Update {
    pub version: String,
    pub notes: String,
    asset: Asset,
    digest: [u8; 32],
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    body: Option<String>,
    assets: Vec<Asset>,
}

#[derive(Clone, Copy, Default)]
pub struct Progress {
    pub bytes: u64,
    pub total: u64,
}

pub enum Event {
    Available(Update),
    Current,
    Progress(Progress),
    Restarting,
    Installed(PathBuf, String),
    Failed(String),
}

#[derive(Clone)]
pub struct Events {
    pub sender: Sender<Event>,
    pub ctx: egui::Context,
}

impl Events {
    fn send(&self, event: Event) {
        let _ = self.sender.send(event);
        self.ctx.request_repaint();
    }
}

fn platform(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    match (os, arch) {
        ("windows", "x86_64") => Some(("lanbridge-windows-x86_64.zip", "lanbridge.exe")),
        ("macos", "aarch64") => Some(("lanbridge-macos-aarch64.tar.gz", "lanbridge")),
        ("macos", "x86_64") => Some(("lanbridge-macos-x86_64.tar.gz", "lanbridge")),
        _ => None,
    }
}

fn latest() -> Result<Option<Update>> {
    let client = Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(15))
        .user_agent(USER_AGENT)
        .build()?;
    let response = client
        .get(format!(
            "https://api.github.com/repos/{GITHUB_OWNER}/{GITHUB_REPO}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .context("contact GitHub Releases")?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let release: Release = response
        .error_for_status()
        .context("GitHub release request failed")?
        .json()
        .context("read latest GitHub release")?;
    let version = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name);
    if semver::Version::parse(version).context("read release version")?
        <= semver::Version::parse(VERSION).context("read current version")?
    {
        return Ok(None);
    }
    let (name, _) = platform(std::env::consts::OS, std::env::consts::ARCH)
        .context("no LanBridge release package for this platform")?;
    let asset = release
        .assets
        .into_iter()
        .find(|asset| asset.name == name)
        .with_context(|| format!("release {} has no {name} asset", release.tag_name))?;
    let expected_url = format!(
        "https://github.com/{GITHUB_OWNER}/{GITHUB_REPO}/releases/download/{}/{name}",
        release.tag_name
    );
    ensure!(
        asset.browser_download_url == expected_url,
        "GitHub returned an unexpected release download URL"
    );
    ensure!(
        (1..=MAX_ARCHIVE).contains(&asset.size),
        "release archive size is outside the allowed range"
    );
    let hash = asset
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .context("GitHub has not provided the release archive SHA-256 digest")?;
    let mut digest = [0; 32];
    hex::decode_to_slice(hash, &mut digest).context("invalid GitHub archive digest")?;
    Ok(Some(Update {
        version: version.into(),
        notes: release.body.unwrap_or_default(),
        asset,
        digest,
    }))
}

pub fn check(events: Events) {
    if platform(std::env::consts::OS, std::env::consts::ARCH).is_none() {
        events.send(Event::Failed(
            "Updates are available on Windows and macOS builds".into(),
        ));
        return;
    }
    std::thread::spawn(move || match latest() {
        Ok(Some(update)) => events.send(Event::Available(update)),
        Ok(None) => events.send(Event::Current),
        Err(error) => events.send(Event::Failed(format!("{error:#}"))),
    });
}

struct DownloadProgress {
    file: File,
    hash: Sha256,
    state: Progress,
    last_report: Instant,
    events: Events,
}

impl Write for DownloadProgress {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.state.bytes + bytes.len() as u64 > self.state.total {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "release download exceeds expected size",
            ));
        }
        let written = self.file.write(bytes)?;
        self.hash.update(&bytes[..written]);
        self.state.bytes += written as u64;
        if self.last_report.elapsed() >= Duration::from_millis(75)
            || self.state.bytes == self.state.total
        {
            self.events.send(Event::Progress(self.state));
            self.last_report = Instant::now();
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn install(update: Update, events: &Events) -> Result<PathBuf> {
    let installed = std::env::current_exe().context("locate the installed executable")?;
    let (_, executable) = platform(std::env::consts::OS, std::env::consts::ARCH)
        .context("this platform has no updater package")?;
    let staging = tempfile::tempdir().context("create private update staging directory")?;
    let archive = staging.path().join(&update.asset.name);
    let mut writer = DownloadProgress {
        file: File::create(&archive).context("stage update archive")?,
        hash: Sha256::new(),
        state: Progress {
            bytes: 0,
            total: update.asset.size,
        },
        last_report: Instant::now(),
        events: events.clone(),
    };
    events.send(Event::Progress(writer.state));
    self_update::Download::from_url(&update.asset.browser_download_url)
        .download_to(&mut writer)
        .context("download update from GitHub")?;
    writer.flush()?;
    writer.file.sync_all()?;
    ensure!(
        writer.state.bytes == writer.state.total,
        "release download was incomplete"
    );
    let actual: [u8; 32] = writer.hash.finalize().into();
    ensure!(
        actual == update.digest,
        "release archive failed the SHA-256 check"
    );
    drop(writer.file);

    #[cfg(target_os = "macos")]
    if let Some(app) = macos::bundle(&installed) {
        macos::install_bundle(&archive, app)?;
        return Ok(installed);
    }

    self_update::Extract::from_source(&archive)
        .extract_file(staging.path(), executable)
        .context("extract executable from verified release archive")?;
    let next = staging.path().join(executable);
    let metadata =
        std::fs::symlink_metadata(&next).context("read extracted executable metadata")?;
    ensure!(
        metadata.is_file() && metadata.len() > 0 && metadata.len() <= MAX_ARCHIVE,
        "invalid release executable"
    );
    validate_binary(&next)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o755))?;
    }
    // self_replace uses the operating system's running-image replacement
    // mechanism, including its Windows cleanup helper for the old image.
    self_update::self_replace::self_replace(&next)
        .context("replace installed LanBridge executable")?;
    Ok(installed)
}

fn validate_binary(path: &std::path::Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", _) => {
            use std::io::{Seek, SeekFrom};
            ensure!(header.starts_with(b"MZ"), "expected a Windows executable");
            file.seek(SeekFrom::Start(0x3c))?;
            let mut offset = [0; 4];
            file.read_exact(&mut offset)?;
            file.seek(SeekFrom::Start(u64::from(u32::from_le_bytes(offset))))?;
            let mut pe = [0; 6];
            file.read_exact(&mut pe)?;
            ensure!(
                pe == *b"PE\0\0\x64\x86",
                "expected a Windows x86_64 executable"
            );
        }
        ("macos", arch) => {
            let cpu: u32 = if arch == "aarch64" {
                0x0100000c
            } else {
                0x01000007
            };
            ensure!(
                header[..4] == [0xcf, 0xfa, 0xed, 0xfe] && header[4..] == cpu.to_le_bytes(),
                "expected a macOS {arch} executable"
            );
        }
        _ => anyhow::bail!("unsupported update platform"),
    }
    Ok(())
}

pub fn restart(exe: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    if let Some(app) = macos::bundle(exe) {
        let status = Command::new("/usr/bin/open")
            .args(["-n", "-a"])
            .arg(app)
            .status()
            .context("open the updated LanBridge.app")?;
        ensure!(
            status.success(),
            "macOS could not open the updated LanBridge.app"
        );
        return Ok(());
    }
    Command::new(exe)
        .spawn()
        .context("start the updated LanBridge")?;
    Ok(())
}

pub fn install_and_restart(update: Update, events: Events) {
    std::thread::spawn(move || match install(update, &events) {
        Ok(exe) => match restart(&exe) {
            Ok(()) => events.send(Event::Restarting),
            Err(error) => events.send(Event::Installed(exe, format!("{error:#}"))),
        },
        Err(error) => events.send(Event::Failed(format!("{error:#}"))),
    });
}

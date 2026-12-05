use super::{capture, java};
use anyhow::{bail, ensure, Context, Result};
use eframe::egui;
use reqwest::{Client, Url};
use serde::Deserialize;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Write},
    path::Path,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{process::Command, sync::watch};

const MOJANG: &str = "piston-meta.mojang.com";
const PAPER: &str = "fill.papermc.io";
const SPIGOT: &str = "hub.spigotmc.org";
const BUILDTOOLS: &str =
    "https://hub.spigotmc.org/jenkins/job/BuildTools/lastSuccessfulBuild/artifact/target/BuildTools.jar";
const MAX_JAR: u64 = 256 * 1024 * 1024;
const MAX_CATALOG: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Vanilla,
    Paper,
    Spigot,
}

impl Kind {
    pub const ALL: [Self; 3] = [Self::Vanilla, Self::Paper, Self::Spigot];

    pub fn label(self) -> &'static str {
        match self {
            Self::Vanilla => "Vanilla",
            Self::Paper => "Paper",
            Self::Spigot => "Spigot",
        }
    }
}

#[derive(Clone)]
pub struct Version {
    pub label: String,
    source: String,
}

#[derive(Clone, Copy)]
pub enum Progress {
    Finding,
    Downloading { received: u64, total: Option<u64> },
    Building,
}

#[derive(Deserialize)]
struct VanillaManifest {
    versions: Vec<VanillaVersion>,
}

#[derive(Deserialize)]
struct VanillaVersion {
    id: String,
    #[serde(rename = "type")]
    channel: String,
    url: String,
}

#[derive(Deserialize)]
struct VanillaDetail {
    downloads: Option<VanillaDownloads>,
}

#[derive(Deserialize)]
struct VanillaDownloads {
    server: Option<VanillaDownload>,
}

#[derive(Deserialize)]
struct VanillaDownload {
    url: String,
    sha1: String,
    size: u64,
}

#[derive(Deserialize)]
struct PaperProject {
    versions: HashMap<String, Vec<String>>,
}

#[derive(Deserialize)]
struct PaperBuild {
    id: u64,
    channel: String,
    downloads: HashMap<String, PaperDownload>,
}

#[derive(Deserialize)]
struct PaperDownload {
    url: String,
    size: Option<u64>,
    checksums: PaperChecksums,
}

#[derive(Deserialize)]
struct PaperChecksums {
    sha256: String,
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() <= 4
                && url.scheme() == "https"
                && url.host_str() == attempt.previous().first().and_then(Url::host_str)
                && url.port_or_known_default() == Some(443)
                && url.username().is_empty()
                && url.password().is_none()
            {
                attempt.follow()
            } else {
                attempt.error("Unexpected redirect from the server provider")
            }
        }))
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(180))
        .user_agent(concat!(
            "LanBridge/",
            env!("CARGO_PKG_VERSION"),
            " (https://github.com/RishabhSihag754/NetMC)"
        ))
        .build()?)
}

fn official_url(url: &str, hosts: &[&str]) -> Result<Url> {
    let url = Url::parse(url)?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some_and(|host| hosts.contains(&host))
            && url.username().is_empty()
            && url.password().is_none()
            && url.port_or_known_default() == Some(443),
        "Provider returned an unexpected download address"
    );
    Ok(url)
}

async fn catalog(client: &Client, url: &str, host: &str) -> Result<Vec<u8>> {
    let mut response = client
        .get(official_url(url, &[host])?)
        .send()
        .await?
        .error_for_status()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len() + chunk.len() <= MAX_CATALOG,
            "Version catalog exceeds its size limit"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

pub async fn versions(kind: Kind) -> Result<Vec<Version>> {
    let client = client()?;
    let versions = match kind {
        Kind::Vanilla => {
            let data = catalog(
                &client,
                &format!("https://{MOJANG}/mc/game/version_manifest_v2.json"),
                MOJANG,
            )
            .await?;
            let manifest: VanillaManifest = serde_json::from_slice(&data)?;
            manifest
                .versions
                .into_iter()
                .filter(|entry| entry.channel == "release")
                .map(|entry| Version {
                    label: entry.id,
                    source: entry.url,
                })
                .collect()
        }
        Kind::Paper => {
            let data = catalog(
                &client,
                &format!("https://{PAPER}/v3/projects/paper"),
                PAPER,
            )
            .await?;
            let project: PaperProject = serde_json::from_slice(&data)?;
            numeric_versions(project.versions.into_values().flatten())
        }
        Kind::Spigot => {
            let data = catalog(&client, &format!("https://{SPIGOT}/versions/"), SPIGOT).await?;
            let mut versions = spigot_versions(std::str::from_utf8(&data)?);
            versions.insert(
                0,
                Version {
                    label: "Latest stable".into(),
                    source: "latest".into(),
                },
            );
            versions
        }
    };
    ensure!(
        !versions.is_empty(),
        "{} returned no versions",
        kind.label()
    );
    Ok(versions)
}

fn numeric_versions(ids: impl IntoIterator<Item = String>) -> Vec<Version> {
    let mut versions: Vec<_> = ids
        .into_iter()
        .filter_map(|id| Some((version_key(&id)?, id)))
        .collect();
    versions.sort_unstable_by(|a, b| b.cmp(a));
    versions.dedup();
    versions
        .into_iter()
        .map(|(_, id)| Version {
            label: id.clone(),
            source: id,
        })
        .collect()
}

fn version_key(id: &str) -> Option<Vec<u32>> {
    let key: Vec<u32> = id
        .split('.')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    (key.len() >= 2 && id.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.')).then_some(key)
}

fn spigot_versions(index: &str) -> Vec<Version> {
    numeric_versions(index.split("href=\"").skip(1).filter_map(|link| {
        link.split('"')
            .next()?
            .strip_suffix(".json")
            .map(str::to_owned)
    }))
}

fn stable_paper_download(builds: Vec<PaperBuild>) -> Result<PaperDownload> {
    builds
        .into_iter()
        .filter(|build| build.channel == "STABLE")
        .filter_map(|mut build| Some((build.id, build.downloads.remove("server:default")?)))
        .max_by_key(|(id, _)| *id)
        .map(|(_, download)| download)
        .context("Paper has no stable server build for this version. Select another version")
}

enum Checksum {
    Sha1(String),
    Sha256(String),
    Unpublished,
}

struct Download {
    url: Url,
    size: Option<u64>,
    checksum: Checksum,
}

pub enum JarStatus {
    Ready,
    Missing,
}

pub fn jar_status(folder: &Path) -> Result<JarStatus> {
    match std::fs::metadata(folder.join("server.jar")) {
        Ok(meta) if meta.is_file() => Ok(JarStatus::Ready),
        Ok(_) => bail!("server.jar exists and is not a file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            ensure!(
                std::fs::symlink_metadata(folder.join("server.jar"))
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound),
                "server.jar is an existing link or is inaccessible"
            );
            Ok(JarStatus::Missing)
        }
        Err(error) => Err(error).context("check the selected folder for server.jar"),
    }
}

pub async fn install(
    kind: Kind,
    version: Version,
    folder: &Path,
    progress: watch::Sender<Progress>,
    ui: egui::Context,
) -> Result<()> {
    ensure!(
        matches!(jar_status(folder)?, JarStatus::Missing),
        "server.jar already exists"
    );
    let client = client()?;
    let mut staged = tempfile::NamedTempFile::new_in(folder)
        .context("create a temporary file in the server folder")?;
    match kind {
        Kind::Vanilla => {
            let data = catalog(&client, &version.source, MOJANG).await?;
            let detail: VanillaDetail = serde_json::from_slice(&data)?;
            let server = detail
                .downloads
                .and_then(|files| files.server)
                .context("Mojang does not provide a server JAR for this version")?;
            let download = Download {
                url: official_url(
                    &server.url,
                    &[
                        "piston-data.mojang.com",
                        "launcher.mojang.com",
                        "launchermeta.mojang.com",
                    ],
                )?,
                size: Some(server.size),
                checksum: Checksum::Sha1(server.sha1),
            };
            download_to(&client, download, staged.as_file_mut(), &progress, &ui).await?;
        }
        Kind::Paper => {
            ensure!(
                version_key(&version.source).is_some(),
                "Invalid Paper version"
            );
            let url = format!(
                "https://{PAPER}/v3/projects/paper/versions/{}/builds",
                version.source
            );
            let builds = serde_json::from_slice(&catalog(&client, &url, PAPER).await?)?;
            let server = stable_paper_download(builds)?;
            let download = Download {
                url: official_url(&server.url, &[PAPER, "fill-data.papermc.io"])?,
                size: server.size,
                checksum: Checksum::Sha256(server.checksums.sha256),
            };
            download_to(&client, download, staged.as_file_mut(), &progress, &ui).await?;
        }
        Kind::Spigot => {
            ensure!(
                version.source == "latest" || version_key(&version.source).is_some(),
                "Invalid Spigot version"
            );
            build_spigot(
                &client,
                &version.source,
                staged.as_file_mut(),
                &progress,
                &ui,
            )
            .await?;
        }
    }
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(folder.join("server.jar"))
        .context("save server.jar without overwriting an existing file")?;
    Ok(())
}

async fn download_to(
    client: &Client,
    download: Download,
    file: &mut std::fs::File,
    progress: &watch::Sender<Progress>,
    ui: &egui::Context,
) -> Result<()> {
    let mut response = if download.url.as_str() == BUILDTOOLS {
        spigot_response(download.url).await?
    } else {
        client.get(download.url).send().await?.error_for_status()?
    };
    let total = download.size.or(response.content_length());
    ensure!(
        total.is_none_or(|size| (4..=MAX_JAR).contains(&size)),
        "JAR exceeds the download size limit"
    );
    let mut received = 0;
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut signature = Vec::<u8>::with_capacity(4);
    while let Some(chunk) = response.chunk().await? {
        received += chunk.len() as u64;
        ensure!(
            received <= MAX_JAR && total.is_none_or(|size| received <= size),
            "Download exceeds the expected size"
        );
        signature.extend(chunk.iter().take(4 - signature.len()));
        match download.checksum {
            Checksum::Sha1(_) => sha1.update(&chunk),
            Checksum::Sha256(_) => sha256.update(&chunk),
            Checksum::Unpublished => {}
        }
        file.write_all(&chunk)?;
        progress.send_replace(Progress::Downloading { received, total });
        ui.request_repaint();
    }
    ensure!(
        signature == b"PK\x03\x04" && total.is_none_or(|size| received == size),
        "Download is incomplete or is not a JAR"
    );
    let valid = match download.checksum {
        Checksum::Sha1(expected) => hex::encode(sha1.finalize()).eq_ignore_ascii_case(&expected),
        Checksum::Sha256(expected) => {
            hex::encode(sha256.finalize()).eq_ignore_ascii_case(&expected)
        }
        Checksum::Unpublished => true,
    };
    ensure!(valid, "Downloaded JAR failed the provider's checksum");
    Ok(())
}

async fn spigot_response(mut url: Url) -> Result<reqwest::Response> {
    // Jenkins may spell its numbered artifact redirect with an http scheme
    // behind its HTTPS proxy. Upgrade that redirect before making the request.
    let client = Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(180))
        .user_agent(concat!("LanBridge/", env!("CARGO_PKG_VERSION")))
        .build()?;
    for _ in 0..5 {
        let response = client.get(url.clone()).send().await?;
        if !response.status().is_redirection() {
            return Ok(response.error_for_status()?);
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .context("Spigot redirected without a download address")?
            .to_str()?;
        let mut next = url.join(location)?;
        if next.scheme() == "http" && next.host_str() == Some(SPIGOT) && next.port().is_none() {
            next.set_scheme("https")
                .map_err(|_| anyhow::anyhow!("could not upgrade Spigot download URL"))?;
        }
        url = official_url(next.as_str(), &[SPIGOT]).with_context(|| {
            format!(
                "Spigot redirected to {}://{}",
                next.scheme(),
                next.host_str().unwrap_or("unknown")
            )
        })?;
    }
    bail!("Too many redirects from Spigot")
}

async fn build_spigot(
    client: &Client,
    version: &str,
    destination: &mut std::fs::File,
    progress: &watch::Sender<Progress>,
    ui: &egui::Context,
) -> Result<()> {
    let workspace = tempfile::tempdir().context("create a separate Spigot build folder")?;
    let tool = workspace.path().join("BuildTools.jar");
    let download = Download {
        url: official_url(BUILDTOOLS, &[SPIGOT])?,
        size: None,
        checksum: Checksum::Unpublished,
    };
    download_to(
        client,
        download,
        &mut std::fs::File::create(&tool)?,
        progress,
        ui,
    )
    .await?;
    let output_dir = workspace.path().join("output");
    std::fs::create_dir(&output_dir)?;
    let mut command = Command::new(java().await);
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    progress.send_replace(Progress::Building);
    ui.request_repaint();
    let mut child = command
        .current_dir(workspace.path())
        .args([
            "-jar",
            "BuildTools.jar",
            "--rev",
            version,
            "--compile",
            "SPIGOT",
            "--output-dir",
        ])
        .arg(&output_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("launch Spigot BuildTools. Install a compatible JDK and Git")?;
    let output = Arc::new(Mutex::new(VecDeque::new()));
    let mut stdout = capture(
        child.stdout.take().context("open BuildTools output")?,
        Arc::clone(&output),
        ui.clone(),
    );
    let mut stderr = capture(
        child.stderr.take().context("open BuildTools errors")?,
        Arc::clone(&output),
        ui.clone(),
    );
    let status = tokio::time::timeout(Duration::from_secs(1800), child.wait()).await;
    if tokio::time::timeout(Duration::from_secs(1), async {
        let _ = tokio::join!(&mut stdout, &mut stderr);
    })
    .await
    .is_err()
    {
        stdout.abort();
        stderr.abort();
    }
    let status = status.context("Spigot BuildTools exceeded its 30-minute limit")??;
    if !status.success() {
        let output = output.lock().unwrap_or_else(|error| error.into_inner());
        let tail: Vec<_> = output
            .iter()
            .rev()
            .filter(|line| !line.trim().is_empty())
            .take(5)
            .cloned()
            .collect();
        bail!(
            "Spigot BuildTools failed. Check your Java and Git installations.\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(output_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.file_type()?.is_file()
            && name
                .to_str()
                .is_some_and(|name| name.starts_with("spigot-") && name.ends_with(".jar"))
        {
            files.push(entry.path());
        }
    }
    ensure!(
        files.len() == 1,
        "Spigot BuildTools did not produce one server JAR"
    );
    let mut file = std::fs::File::open(&files[0])?;
    ensure!(
        (4..=MAX_JAR).contains(&file.metadata()?.len()),
        "Built Spigot JAR has an invalid size"
    );
    io::copy(&mut file, destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "uses the live Minecraft provider servers"]
    async fn downloads_from_official_minecraft_providers() -> Result<()> {
        let test = |kind: Kind| async move {
            let versions = versions(kind).await?;
            let folder = tempfile::tempdir()?;
            let (progress, _receiver) = watch::channel(Progress::Finding);
            let ui = egui::Context::default();
            if kind == Kind::Spigot {
                ensure!(
                    versions.iter().any(|v| v.label == "1.21.11"),
                    "revision missing from the Spigot index"
                );
                download_to(
                    &client()?,
                    Download {
                        url: official_url(BUILDTOOLS, &[SPIGOT])?,
                        size: None,
                        checksum: Checksum::Unpublished,
                    },
                    &mut std::fs::File::create(folder.path().join("BuildTools.jar"))?,
                    &progress,
                    &ui,
                )
                .await?;
            } else {
                let version = versions
                    .into_iter()
                    .find(|version| version.label == "1.21.11")
                    .context("Minecraft 1.21.11 is missing")?;
                install(kind, version, folder.path(), progress, ui).await?;
                assert!(matches!(jar_status(folder.path())?, JarStatus::Ready));
            }
            Ok::<_, anyhow::Error>(())
        };
        let results = futures_util::future::join_all(Kind::ALL.into_iter().map(test)).await;
        let mut failures = Vec::new();
        for (kind, result) in Kind::ALL.into_iter().zip(results) {
            match result {
                Ok(()) => println!("{} download verified", kind.label()),
                Err(error) => failures.push(format!("{}: {error:#}", kind.label())),
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("\n"));
        Ok(())
    }

    #[test]
    fn spigot_catalog_uses_numeric_revision_links() {
        let versions = spigot_versions(
            r#"<a href="26.3.json"><a href="1.21.9.json"><a href="1.21.11.json"><a href="latest.json"><a href="/other.json">"#,
        );
        assert_eq!(
            versions
                .iter()
                .map(|v| v.label.as_str())
                .collect::<Vec<_>>(),
            ["26.3", "1.21.11", "1.21.9"]
        );
    }

    #[test]
    fn paper_picks_highest_stable_server_build() -> Result<()> {
        let input = r#"[
            {"id":99,"channel":"ALPHA","downloads":{"server:default":{"url":"preview","checksums":{"sha256":"1"}}}},
            {"id":1,"channel":"STABLE","downloads":{"server:default":{"url":"old","checksums":{"sha256":"2"}}}},
            {"id":2,"channel":"STABLE","downloads":{"server:default":{"url":"stable","checksums":{"sha256":"3"}}}}
        ]"#;
        assert_eq!(
            stable_paper_download(serde_json::from_str(input)?)?.url,
            "stable"
        );
        Ok(())
    }

    #[test]
    fn recognizes_folders_without_a_jar_and_rejects_unofficial_hosts() -> Result<()> {
        let folder = tempfile::tempdir()?;
        assert!(matches!(jar_status(folder.path())?, JarStatus::Missing));
        std::fs::write(folder.path().join("server.jar"), b"existing server")?;
        assert!(matches!(jar_status(folder.path())?, JarStatus::Ready));
        assert!(official_url("https://fill.papermc.io.example/server.jar", &[PAPER]).is_err());
        Ok(())
    }
}

use super::{
    environment::Flavor,
    installer::{catalog, client, download_to, official_url, Checksum, Download, Progress},
};
use anyhow::{ensure, Context, Result};
use eframe::egui;
use reqwest::Url;
use serde::Deserialize;
use std::{collections::HashMap, path::Path};
use tokio::sync::watch;

const HOST: &str = "hangar.papermc.io";

#[derive(Deserialize)]
struct Page<T> {
    result: Vec<T>,
}

#[derive(Clone, Deserialize)]
pub struct Project {
    id: u64,
    pub name: String,
    namespace: Namespace,
}

#[derive(Clone, Deserialize)]
struct Namespace {
    owner: String,
}

impl Project {
    pub fn owner(&self) -> &str {
        &self.namespace.owner
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Release {
    name: String,
    downloads: HashMap<String, Hosted>,
    platform_dependencies: HashMap<String, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hosted {
    file_info: Option<FileInfo>,
    download_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileInfo {
    name: String,
    size_bytes: u64,
    sha256_hash: String,
}

#[derive(Clone)]
pub struct Plugin {
    pub release: String,
    pub name: String,
    size: u64,
    checksum: String,
    url: Url,
}

pub async fn search(query: &str) -> Result<Vec<Project>> {
    ensure!(
        (1..=100).contains(&query.trim().len()),
        "Enter a plugin name"
    );
    let mut url = Url::parse(&format!("https://{HOST}/api/v1/projects"))?;
    url.query_pairs_mut().extend_pairs([
        ("query", query.trim()),
        ("platform", "PAPER"),
        ("limit", "25"),
    ]);
    let page: Page<Project> =
        serde_json::from_slice(&catalog(&client()?, url.as_str(), HOST).await?)?;
    Ok(page.result)
}

pub async fn releases(project: &Project, minecraft: &str) -> Result<Vec<Plugin>> {
    ensure!(
        super::environment::valid_version(minecraft),
        "Enter the exact Minecraft version first"
    );
    let mut url = Url::parse(&format!(
        "https://{HOST}/api/v1/projects/{}/versions",
        project.id
    ))?;
    url.query_pairs_mut().extend_pairs([
        ("platform", "PAPER"),
        ("platformVersion", minecraft),
        ("includeHiddenChannels", "false"),
        ("limit", "25"),
    ]);
    let response: Page<Release> =
        serde_json::from_slice(&catalog(&client()?, url.as_str(), HOST).await?)?;
    Ok(response
        .result
        .into_iter()
        .filter_map(|release| hosted_plugin(release, minecraft))
        .collect())
}

fn hosted_plugin(mut release: Release, minecraft: &str) -> Option<Plugin> {
    if !release
        .platform_dependencies
        .get("PAPER")?
        .iter()
        .any(|v| v == minecraft)
    {
        return None;
    }
    let download = release.downloads.remove("PAPER")?;
    let file = download.file_info?;
    // Use the name verbatim only for portable single-component JAR names.
    let safe_name = file.name.len() <= 180
        && file.name.ends_with(".jar")
        && file
            .name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.+ ()".contains(c))
        && !file.name.starts_with('.');
    if !safe_name
        || file.sha256_hash.len() != 64
        || !file.sha256_hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(Plugin {
        release: release.name,
        name: file.name,
        size: file.size_bytes,
        checksum: file.sha256_hash,
        url: official_url(&download.download_url?, &[HOST, "hangarcdn.papermc.io"]).ok()?,
    })
}

pub async fn install(
    folder: &Path,
    flavor: Flavor,
    plugin: Plugin,
    ui: egui::Context,
) -> Result<String> {
    ensure!(flavor.supports_plugins(), "Select a Paper or Spigot server");
    let plugins = folder.join("plugins");
    match std::fs::symlink_metadata(&plugins) {
        Ok(meta) => ensure!(
            meta.file_type().is_dir(),
            "The plugins path must be a directory inside the server"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir(&plugins)?
        }
        Err(error) => return Err(error).context("open the server plugins directory"),
    }
    let (progress, _) = watch::channel(Progress::Finding);
    let mut staged = tempfile::NamedTempFile::new_in(&plugins)?;
    download_to(
        &client()?,
        Download {
            url: plugin.url,
            size: Some(plugin.size),
            checksum: Checksum::Sha256(plugin.checksum),
        },
        staged.as_file_mut(),
        &progress,
        &ui,
    )
    .await?;
    {
        let mut jar =
            zip::ZipArchive::new(staged.reopen()?).context("open the verified plugin JAR")?;
        if flavor == Flavor::Spigot {
            ensure!(
                jar.by_name("plugin.yml").is_ok(),
                "This build uses Paper-only plugin metadata. Choose a Spigot-compatible build"
            );
        } else {
            ensure!(
                jar.by_name("plugin.yml").is_ok() || jar.by_name("paper-plugin.yml").is_ok(),
                "This JAR has no Paper plugin descriptor"
            );
        }
    }
    staged.as_file().sync_all()?;
    staged
        .persist_noclobber(plugins.join(&plugin.name))
        .context("A plugin with this filename already exists")?;
    Ok(plugin.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "uses the live Hangar API and CDN"]
    async fn searches_and_installs_from_live_hangar() -> Result<()> {
        let project = search("ViaVersion")
            .await?
            .into_iter()
            .find(|project| project.name == "ViaVersion" && project.owner() == "ViaVersion")
            .context("ViaVersion is missing from the Hangar search results")?;
        let plugin = releases(&project, "1.21.11")
            .await?
            .into_iter()
            .next()
            .context("Hangar returned no hosted ViaVersion build for 1.21.11")?;
        let folder = tempfile::tempdir()?;
        let name = install(
            folder.path(),
            Flavor::Spigot,
            plugin,
            egui::Context::default(),
        )
        .await?;
        assert!(folder.path().join("plugins").join(name).is_file());
        Ok(())
    }

    #[test]
    fn only_lists_compatible_hangar_hosted_jars() -> Result<()> {
        let payload = r#"{"name":"1.0","downloads":{"PAPER":{"fileInfo":{"name":"Example.jar","sizeBytes":123,"sha256Hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"downloadUrl":"https://hangarcdn.papermc.io/plugins/example.jar"}},"platformDependencies":{"PAPER":["1.21.11"]}}"#;
        assert!(hosted_plugin(serde_json::from_str(payload)?, "1.21.11").is_some());
        assert!(hosted_plugin(serde_json::from_str(payload)?, "1.21.10").is_none());
        assert!(hosted_plugin(
            serde_json::from_str(&payload.replace("Example.jar", "../Example.jar"))?,
            "1.21.11"
        )
        .is_none());
        Ok(())
    }
}

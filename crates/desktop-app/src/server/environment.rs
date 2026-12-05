use super::installer::{self, Kind, Progress};
use anyhow::{bail, ensure, Context, Result};
use eframe::egui;
use std::{
    fs,
    io::{Read, Seek},
    path::{Component, Path, PathBuf},
};
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    Vanilla,
    Paper,
    Spigot,
}

impl Flavor {
    pub const ALL: [Self; 3] = [Self::Vanilla, Self::Paper, Self::Spigot];

    pub fn label(self) -> &'static str {
        match self {
            Self::Vanilla => "Vanilla",
            Self::Paper => "Paper",
            Self::Spigot => "Spigot",
        }
    }

    pub fn supports_plugins(self) -> bool {
        self != Self::Vanilla
    }
}

pub struct ServerInfo {
    pub flavor: Flavor,
    pub version: Option<String>,
}

pub fn inspect(path: &Path) -> Result<ServerInfo> {
    let mut jar = zip::ZipArchive::new(fs::File::open(path)?).context("read server JAR")?;
    let manifest =
        entry(&mut jar, "META-INF/MANIFEST.MF").context("Missing server JAR manifest")?;
    let main = manifest
        .lines()
        .find_map(|line| line.strip_prefix("Main-Class:"))
        .map(str::trim);
    let flavor = match main {
        Some(main)
            if main.starts_with("io.papermc.paperclip.")
                || main.starts_with("com.destroystokyo.paperclip.") =>
        {
            Flavor::Paper
        }
        Some(main) if main.starts_with("org.bukkit.craftbukkit.") => Flavor::Spigot,
        Some(
            "net.minecraft.bundler.Main"
            | "net.minecraft.server.Main"
            | "net.minecraft.server.MinecraftServer",
        ) => Flavor::Vanilla,
        _ => bail!("Could not identify this server as Vanilla, Paper, or Spigot"),
    };
    let version = entry(&mut jar, "version.json")
        .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
        .and_then(|data| data["id"].as_str().map(str::to_owned))
        .or_else(|| {
            entry(&mut jar, "META-INF/versions.list")?
                .lines()
                .next()?
                .split('\t')
                .nth(1)
                .map(str::to_owned)
        })
        .filter(|value| valid_version(value));
    Ok(ServerInfo { flavor, version })
}

fn entry(jar: &mut zip::ZipArchive<impl Read + Seek>, name: &str) -> Option<String> {
    let mut text = String::new();
    jar.by_name(name)
        .ok()?
        .take(128 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

pub fn valid_version(version: &str) -> bool {
    version.len() <= 24
        && version.split('.').count() >= 2
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

pub async fn switch(
    source: PathBuf,
    target: Flavor,
    minecraft: String,
    spigot_jar: Option<PathBuf>,
    ui: egui::Context,
) -> Result<PathBuf> {
    ensure!(
        valid_version(&minecraft),
        "Enter an exact Minecraft release version"
    );
    let current = inspect(&source.join("server.jar"))?;
    ensure!(current.flavor != target, "Choose another server type");
    require_version(&current, &minecraft)?;
    let parent = source
        .parent()
        .context("The server folder must have a parent directory")?;
    let stage = tempfile::Builder::new()
        .prefix(&format!("LanBridge-{}-", target.label()))
        .tempdir_in(parent)
        .context("create a copy next to your original server folder")?;

    if target == Flavor::Spigot {
        let selected = spigot_jar.context("Select your existing Spigot JAR")?;
        let info = inspect(&selected)?;
        ensure!(info.flavor == Flavor::Spigot, "Select a Spigot server JAR");
        require_version(&info, &minecraft)?;
        copy_jar(&selected, &stage.path().join("server.jar"))?;
    } else {
        let kind = if target == Flavor::Vanilla {
            Kind::Vanilla
        } else {
            Kind::Paper
        };
        let version = installer::versions(kind)
            .await?
            .into_iter()
            .find(|version| version.label == minecraft)
            .with_context(|| {
                format!("{} has no release for Minecraft {minecraft}", kind.label())
            })?;
        let (progress, _) = watch::channel(Progress::Finding);
        installer::install(kind, version, stage.path(), progress, ui).await?;
    }

    tokio::task::spawn_blocking(move || {
        copy_tree(&source, stage.path(), true)?;
        prepare_world(stage.path(), current.flavor, target, &minecraft)?;
        Ok(stage.keep())
    })
    .await
    .context("server copy task stopped")?
}

fn require_version(info: &ServerInfo, version: &str) -> Result<()> {
    if let Some(found) = &info.version {
        ensure!(found == version, "The {} JAR is for Minecraft {found}. Choose the same Minecraft version for both servers", info.flavor.label());
    }
    Ok(())
}

fn copy_jar(source: &Path, dest: &Path) -> Result<()> {
    fs::copy(source, dest).context("copy the selected Spigot JAR")?;
    Ok(())
}

fn copy_tree(source: &Path, dest: &Path, skip_jar: bool) -> Result<()> {
    for item in fs::read_dir(source)? {
        let item = item?;
        if skip_jar && item.file_name() == "server.jar" {
            continue;
        }
        let dest = dest.join(item.file_name());
        let file_type = item.file_type()?;
        if file_type.is_dir() {
            fs::create_dir(&dest)?;
            copy_tree(&item.path(), &dest, false)?;
        } else if file_type.is_file() {
            fs::copy(item.path(), dest)?;
        } else {
            bail!(
                "Cannot safely copy a linked or special file: {}",
                item.path().display()
            );
        }
    }
    Ok(())
}

fn prepare_world(folder: &Path, from: Flavor, to: Flavor, minecraft: &str) -> Result<()> {
    let props = match fs::read_to_string(folder.join("server.properties")) {
        Ok(props) => props,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("read server.properties in the copy"),
    };
    let name = props
        .lines()
        .rev()
        .find_map(|line| {
            let line = line.trim_start();
            let rest = line.strip_prefix("level-name")?;
            let delim = rest.chars().next()?;
            if !(delim.is_whitespace() || delim == '=' || delim == ':') {
                return None;
            }
            Some(rest.trim_start().trim_start_matches(['=', ':']).trim())
        })
        .unwrap_or("world");
    ensure!(
        !name.contains(['\\', '/', ':'])
            && matches!(
                Path::new(name).components().collect::<Vec<_>>().as_slice(),
                [Component::Normal(_)]
            ),
        "This level-name needs a manual world migration"
    );
    let level = folder.join(name);
    let modern = minecraft
        .split('.')
        .next()
        .and_then(|n| n.parse::<u32>().ok())
        .is_some_and(|n| n >= 26);
    if from == Flavor::Spigot && modern && level.exists() {
        bail!("This modern Spigot world needs a manual migration before switching. The original server folder is intact");
    }
    if to == Flavor::Spigot && from == Flavor::Paper && modern && level.exists() {
        bail!("Paper does not support switching this modern world directly to Spigot. Keep Paper or switch to Vanilla first");
    }
    if from == Flavor::Spigot && to == Flavor::Paper && !modern {
        return Ok(());
    }
    if to != Flavor::Vanilla && !(to == Flavor::Spigot && from == Flavor::Paper) {
        return Ok(());
    }
    if from == Flavor::Vanilla {
        return Ok(());
    }

    let mut moves = Vec::new();
    if from == Flavor::Paper && modern {
        let root = level.join("dimensions/minecraft/overworld/data/minecraft");
        let target = level.join("data/minecraft");
        for file in [
            "game_rules.dat",
            "scheduled_events.dat",
            "wandering_trader.dat",
            "weather.dat",
            "world_gen_settings.dat",
        ] {
            let source = root.join(file);
            if source.is_file() {
                moves.push((source, target.join(file)));
            }
        }
    } else {
        for (suffix, dimension) in [("nether", "DIM-1"), ("the_end", "DIM1")] {
            let source = folder.join(format!("{name}_{suffix}")).join(dimension);
            if source.is_dir() {
                moves.push((source, level.join(dimension)));
            }
        }
    }
    for (source, target) in moves {
        fs::create_dir_all(target.parent().context("invalid world path")?)?;
        if target.try_exists()? {
            // Preserve the inactive dimension/data found in the copied folder.
            let backup = tempfile::Builder::new()
                .prefix(".lanbridge-world-backup-")
                .tempdir_in(folder)?;
            fs::rename(
                &target,
                backup
                    .path()
                    .join(target.file_name().context("invalid world filename")?),
            )?;
            let _ = backup.keep();
        }
        fs::rename(source, target).context("migrate world data in the copy")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_modern_paper_world_metadata_into_vanilla_layout() -> Result<()> {
        let copy = tempfile::tempdir()?;
        let paper = copy
            .path()
            .join("world/dimensions/minecraft/overworld/data/minecraft");
        let vanilla = copy.path().join("world/data/minecraft");
        fs::create_dir_all(&paper)?;
        fs::write(paper.join("game_rules.dat"), "rules")?;
        fs::write(paper.join("other.dat"), "keep")?;
        assert!(prepare_world(copy.path(), Flavor::Paper, Flavor::Spigot, "26.1").is_err());
        prepare_world(copy.path(), Flavor::Paper, Flavor::Vanilla, "26.1")?;
        assert_eq!(fs::read_to_string(vanilla.join("game_rules.dat"))?, "rules");
        assert_eq!(fs::read_to_string(paper.join("other.dat"))?, "keep");
        Ok(())
    }

    #[test]
    fn copies_legacy_world_and_preserves_original_and_inactive_dimension() -> Result<()> {
        let original = tempfile::tempdir()?;
        let copy = tempfile::tempdir()?;
        for path in [
            "custom",
            "custom/DIM-1",
            "custom_nether",
            "custom_nether/DIM-1",
            "plugins",
        ] {
            fs::create_dir(original.path().join(path))?;
        }
        fs::write(
            original.path().join("server.properties"),
            "level-name=custom\n",
        )?;
        fs::write(original.path().join("custom_nether/DIM-1/chunk"), "current")?;
        fs::write(original.path().join("custom/DIM-1/chunk"), "inactive")?;
        fs::write(original.path().join("plugins/settings"), "keep")?;
        fs::write(original.path().join("server.jar"), "old jar")?;
        fs::write(copy.path().join("server.jar"), "new jar")?;
        copy_tree(original.path(), copy.path(), true)?;
        prepare_world(copy.path(), Flavor::Paper, Flavor::Vanilla, "1.21.11")?;
        assert_eq!(
            fs::read_to_string(copy.path().join("custom/DIM-1/chunk"))?,
            "current"
        );
        assert_eq!(
            fs::read_to_string(original.path().join("custom/DIM-1/chunk"))?,
            "inactive"
        );
        assert_eq!(
            fs::read_to_string(copy.path().join("plugins/settings"))?,
            "keep"
        );
        assert_eq!(
            fs::read_to_string(copy.path().join("server.jar"))?,
            "new jar"
        );
        assert!(fs::read_dir(copy.path())?.any(|entry| entry.is_ok_and(|e| e
            .file_name()
            .to_string_lossy()
            .starts_with(".lanbridge-world-backup-"))));
        Ok(())
    }
}

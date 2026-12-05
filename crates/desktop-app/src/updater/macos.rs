use anyhow::{ensure, Context, Result};
use std::{ffi::CString, os::unix::ffi::OsStrExt, path::Path, process::Command};

pub fn bundle(executable: &Path) -> Option<&Path> {
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.ends_with("MacOS")
        && contents.ends_with("Contents")
        && app.extension()?.eq_ignore_ascii_case("app"))
    .then_some(app)
}

pub fn install_bundle(archive: &Path, app: &Path) -> Result<()> {
    // The archive is already digest-checked. Stage beside the installed app
    // so the entire signed bundle can be exchanged on the same filesystem.
    let parent = app.parent().context("locate the application folder")?;
    let stage = tempfile::Builder::new()
        .prefix(".lanbridge-update-")
        .tempdir_in(parent)
        .context("create an update directory beside LanBridge.app")?;
    self_update::Extract::from_source(archive)
        .extract_into(stage.path())
        .context("extract the updated app bundle")?;
    let next = stage.path().join("LanBridge.app");
    super::validate_binary(&next.join("Contents/MacOS/lanbridge"))?;
    let verification = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(&next)
        .output()
        .context("check the updated application signature")?;
    ensure!(
        verification.status.success(),
        "Updated app signature check failed: {}",
        String::from_utf8_lossy(&verification.stderr).trim()
    );
    let from = CString::new(next.as_os_str().as_bytes())?;
    let to = CString::new(app.as_os_str().as_bytes())?;
    // SAFETY: both strings are NUL terminated and valid throughout the call.
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) };
    if result != 0 {
        return Err(std::io::Error::last_os_error())
            .context("replace the installed LanBridge.app bundle");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the signed macOS package built by GitHub Actions"]
    fn installs_packaged_macos_bundle() -> Result<()> {
        let archive =
            std::env::var_os("LANBRIDGE_TEST_MAC_ARCHIVE").context("set the package archive")?;
        let root = tempfile::tempdir()?;
        let app = root.path().join("Renamed LanBridge.app");
        std::fs::create_dir(&app)?;
        std::fs::write(app.join("old"), b"previous version")?;
        install_bundle(Path::new(&archive), &app)?;
        assert!(app.join("Contents/Info.plist").is_file());
        assert!(app.join("Contents/MacOS/lanbridge").is_file());
        assert!(!app.join("old").exists());
        // Standalone installs in earlier releases extract this path directly.
        self_update::Extract::from_source(Path::new(&archive))
            .extract_file(root.path(), "lanbridge")?;
        super::super::validate_binary(&root.path().join("lanbridge"))
    }
}

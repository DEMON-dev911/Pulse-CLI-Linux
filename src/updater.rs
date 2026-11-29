use std::io::{Cursor, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use flate2::read::GzDecoder;
use serde::Deserialize;

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/DEMON-dev911/Pulse-CLI/releases/latest";

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

async fn latest_release() -> Result<Release> {
    let response = reqwest::Client::builder()
        .user_agent("Pulse-CLI")
        .timeout(Duration::from_secs(20))
        .build()?
        .get(LATEST_RELEASE_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .context("requesting the latest GitHub release")?
        .error_for_status()
        .context("GitHub release lookup failed")?;
    response
        .json::<Release>()
        .await
        .context("parsing the latest GitHub release")
}

fn version_is_newer(latest: &str, current: &str) -> bool {
    let parse = |value: &str| {
        value
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map(|part| {
                part.chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect::<Vec<_>>()
    };
    let latest = parse(latest);
    let current = parse(current);
    for index in 0..latest.len().max(current.len()) {
        match latest
            .get(index)
            .copied()
            .unwrap_or(0)
            .cmp(&current.get(index).copied().unwrap_or(0))
        {
            std::cmp::Ordering::Greater => return true,
            std::cmp::Ordering::Less => return false,
            std::cmp::Ordering::Equal => {}
        }
    }
    false
}

fn asset_name() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("pulse-macos-arm64.tar.gz"),
        ("macos", "x86_64") => Ok("pulse-macos-x86_64.tar.gz"),
        ("linux", "x86_64") => Ok("pulse-linux-x86_64.tar.gz"),
        ("windows", "x86_64") => Ok("pulse-windows-x86_64.zip"),
        (os, arch) => bail!("automatic updates are not packaged for {os}-{arch}"),
    }
}

fn binary_from_archive(name: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    if name.ends_with(".zip") {
        let mut archive =
            zip::ZipArchive::new(Cursor::new(bytes)).context("opening downloaded ZIP archive")?;
        let mut entry = archive
            .by_name("pulse.exe")
            .context("release archive does not contain pulse.exe")?;
        let mut binary = Vec::new();
        entry.read_to_end(&mut binary)?;
        return Ok(binary);
    }
    let decoder = GzDecoder::new(Cursor::new(bytes));
    let mut archive = tar::Archive::new(decoder);
    for entry in archive.entries().context("reading release tarball")? {
        let mut entry = entry.context("reading release archive entry")?;
        if entry
            .path()
            .ok()
            .and_then(|path| path.file_name().map(|name| name.to_os_string()))
            .is_some_and(|name| name == "pulse")
        {
            let mut binary = Vec::new();
            entry.read_to_end(&mut binary)?;
            return Ok(binary);
        }
    }
    bail!("release archive does not contain the pulse executable")
}

fn set_executable(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(_path, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("setting executable permissions on {}", _path.display()))?;
    }
    Ok(())
}

fn install_binary(binary: &[u8], executable: &Path) -> Result<()> {
    let parent = executable
        .parent()
        .context("current executable has no parent directory")?;
    let adjacent = parent.join(format!(".pulse-update-{}", std::process::id()));
    let (staged, mut file, elevate) = match create_staged_file(&adjacent) {
        Ok(file) => (adjacent, file, false),
        #[cfg(unix)]
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let staged = std::env::temp_dir().join(format!(".pulse-update-{}", std::process::id()));
            let file = create_staged_file(&staged)
                .with_context(|| format!("creating staged update {}", staged.display()))?;
            (staged, file, true)
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("creating staged update {}", adjacent.display()));
        }
    };
    file.write_all(binary)
        .with_context(|| format!("writing staged update {}", staged.display()))?;
    file.sync_all()?;
    drop(file);
    set_executable(&staged)?;

    #[cfg(windows)]
    let _ = elevate;

    #[cfg(windows)]
    {
        let old = windows_old_path(executable);
        if old.exists() {
            std::fs::remove_file(&old)
                .with_context(|| format!("removing prior backup {}", old.display()))?;
        }
        std::fs::rename(executable, &old)
            .with_context(|| format!("moving running executable to {}", old.display()))?;
        if let Err(error) = std::fs::rename(&staged, executable) {
            let _ = std::fs::rename(&old, executable);
            return Err(error)
                .with_context(|| format!("installing staged update at {}", executable.display()));
        }
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        {
            let status = Command::new("codesign")
                .args(["--force", "--deep", "--sign", "-"])
                .arg(&staged)
                .status()
                .context("starting codesign for the staged update")?;
            anyhow::ensure!(status.success(), "codesign failed for the staged update");
        }

        #[cfg(unix)]
        let install_result = if elevate {
            install_with_sudo(&staged, executable)
        } else {
            match std::fs::rename(&staged, executable) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    install_with_sudo(&staged, executable)
                }
                Err(error) => Err(error)
                    .with_context(|| format!("atomically replacing {}", executable.display())),
            }
        };
        #[cfg(not(unix))]
        let install_result = std::fs::rename(&staged, executable)
            .with_context(|| format!("atomically replacing {}", executable.display()));
        install_result?;
        if staged.exists() {
            std::fs::remove_file(&staged)
                .with_context(|| format!("removing staged update {}", staged.display()))?;
        }
    }
    Ok(())
}

fn create_staged_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn install_with_sudo(staged: &Path, executable: &Path) -> Result<()> {
    let status = Command::new("sudo")
        .arg("install")
        .arg("-m")
        .arg("755")
        .arg(staged)
        .arg(executable)
        .status()
        .context("starting sudo to install the updated executable")?;
    anyhow::ensure!(
        status.success(),
        "sudo could not install the updated executable"
    );
    Ok(())
}

#[cfg(windows)]
fn windows_old_path(executable: &Path) -> std::path::PathBuf {
    let mut old = executable.as_os_str().to_os_string();
    old.push(".old");
    std::path::PathBuf::from(old)
}

#[cfg(windows)]
pub fn cleanup_previous_binary() {
    if let Ok(executable) = std::env::current_exe() {
        let old = windows_old_path(&executable);
        if old.exists() {
            let _ = std::fs::remove_file(old);
        }
    }
}

#[cfg(not(windows))]
pub fn cleanup_previous_binary() {}

pub async fn check_for_update() -> Result<Option<String>> {
    let release = latest_release().await?;
    Ok(version_is_newer(&release.tag_name, env!("CARGO_PKG_VERSION")).then_some(release.tag_name))
}

pub fn spawn_background_check() {
    std::thread::spawn(|| {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => return,
        };
        if runtime
            .block_on(check_for_update())
            .ok()
            .flatten()
            .is_some()
        {
            eprintln!("Update available: pulse -upd");
        }
    });
}

pub async fn update() -> Result<()> {
    let release = latest_release().await?;
    if !version_is_newer(&release.tag_name, env!("CARGO_PKG_VERSION")) {
        println!("Pulse CLI is up to date ({})", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let expected_asset = asset_name()?;
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == expected_asset)
        .ok_or_else(|| anyhow!("release {} has no {expected_asset} asset", release.tag_name))?;
    let bytes = reqwest::Client::builder()
        .user_agent("Pulse-CLI")
        .timeout(Duration::from_secs(120))
        .build()?
        .get(&asset.browser_download_url)
        .send()
        .await
        .context("downloading the release asset")?
        .error_for_status()
        .context("release asset download failed")?
        .bytes()
        .await
        .context("reading downloaded release asset")?;
    let binary = binary_from_archive(expected_asset, &bytes)?;
    let executable = std::env::current_exe().context("locating the current executable")?;
    install_binary(&binary, &executable)?;
    println!(
        "Updated Pulse CLI to {}! All API keys, settings, and memories preserved.",
        release.tag_name
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_versions_numerically() {
        assert!(version_is_newer("v4.10.0", "4.9.9"));
        assert!(!version_is_newer("v4.0.0", "4.0.0"));
        assert!(!version_is_newer("v3.9.9", "4.0.0"));
    }
}

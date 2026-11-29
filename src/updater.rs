#[allow(unused_imports)]
use std::io::{Cursor, Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use serde::Deserialize;

const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/DEMON-dev911/Pulse-CLI/releases/latest";

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

/// Query GitHub Releases Latest Endpoint, falling back to direct asset URLs if rate-limited or unavailable.
async fn latest_release() -> Result<Release> {
    let client = reqwest::Client::builder()
        .user_agent("pulse-cli")
        .timeout(Duration::from_secs(20))
        .build()?;

    let api_res = client
        .get(LATEST_RELEASE_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header(reqwest::header::USER_AGENT, "pulse-cli")
        .send()
        .await;

    if let Ok(response) = api_res {
        if response.status().is_success() {
            if let Ok(rel) = response.json::<Release>().await {
                return Ok(rel);
            }
        }
    }

    // Direct fallback if GitHub API is rate-limited or blocked
    let expected = asset_name()?;
    let fallback_asset_url = format!(
        "https://github.com/DEMON-dev911/Pulse-CLI/releases/latest/download/{expected}"
    );
    let checksum_url =
        "https://github.com/DEMON-dev911/Pulse-CLI/releases/latest/download/SHA256SUMS.txt"
            .to_string();

    Ok(Release {
        tag_name: "latest".to_string(),
        assets: vec![
            ReleaseAsset {
                name: expected.to_string(),
                browser_download_url: fallback_asset_url,
            },
            ReleaseAsset {
                name: "SHA256SUMS.txt".to_string(),
                browser_download_url: checksum_url,
            },
        ],
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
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

fn install_binary(binary: &[u8], executable: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        let temp_dir = std::env::temp_dir();
        let staged = temp_dir.join(format!("pulse-update-{}.exe", std::process::id()));
        std::fs::write(&staged, binary)
            .with_context(|| format!("writing staged update {}", staged.display()))?;

        let old = windows_old_path(executable);
        if old.exists() {
            let _ = std::fs::remove_file(&old);
        }
        std::fs::rename(executable, &old)
            .with_context(|| format!("moving running executable to {}", old.display()))?;

        if let Err(_error) = std::fs::rename(&staged, executable) {
            if let Err(copy_err) = std::fs::copy(&staged, executable) {
                let _ = std::fs::rename(&old, executable);
                return Err(copy_err)
                    .with_context(|| format!("installing staged update at {}", executable.display()));
            }
            let _ = std::fs::remove_file(&staged);
        }
        println!("Updated Pulse CLI. Restart your terminal or run pulse.");
        return Ok(());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = std::env::temp_dir();
        let staged = temp_dir.join(format!(".pulse-update-{}", std::process::id()));

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&staged)
            .with_context(|| format!("creating staged update {}", staged.display()))?;
        file.write_all(binary)?;
        file.sync_all()?;
        drop(file);

        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));

        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("codesign")
                .args(["--force", "--deep", "--sign", "-"])
                .arg(&staged)
                .status();
        }

        let direct_replace = (|| -> std::io::Result<()> {
            if std::fs::rename(&staged, executable).is_ok() {
                return Ok(());
            }
            let _ = std::fs::remove_file(executable);
            std::fs::copy(&staged, executable)?;
            let _ = std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o755));
            let _ = std::fs::remove_file(&staged);
            Ok(())
        })();

        match direct_replace {
            Ok(()) => {
                #[cfg(target_os = "macos")]
                {
                    let _ = Command::new("codesign")
                        .args(["--force", "--deep", "--sign", "-"])
                        .arg(executable)
                        .status();
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                println!("Elevated permissions required to update {}", executable.display());
                install_with_sudo(&staged, executable)?;
                let _ = std::fs::remove_file(&staged);
            }
            Err(error) => {
                let _ = std::fs::remove_file(&staged);
                return Err(error).with_context(|| format!("replacing {}", executable.display()));
            }
        }

        Ok(())
    }
}

#[cfg(unix)]
fn install_with_sudo(staged: &Path, executable: &Path) -> Result<()> {
    let mut cmd = Command::new("sudo");
    cmd.args(["-p", "Enter password to update Pulse CLI: ", "sh", "-c"]);

    #[cfg(target_os = "macos")]
    cmd.arg("rm -f \"$1\" && cp \"$2\" \"$1\" && chmod 0755 \"$1\" && codesign --force --deep --sign - \"$1\"");

    #[cfg(not(target_os = "macos"))]
    cmd.arg("rm -f \"$1\" && cp \"$2\" \"$1\" && chmod 0755 \"$1\"");

    cmd.arg("_").arg(executable).arg(staged);

    let status = cmd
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
    if release.tag_name != "latest"
        && version_is_newer(&release.tag_name, env!("CARGO_PKG_VERSION"))
    {
        Ok(Some(release.tag_name))
    } else {
        Ok(None)
    }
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

pub async fn update(force: bool) -> Result<()> {
    let release = latest_release().await?;
    let remote_is_newer = release.tag_name != "latest"
        && version_is_newer(&release.tag_name, env!("CARGO_PKG_VERSION"));

    if !remote_is_newer && !force {
        println!("Pulse CLI is up to date (v{})", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let expected_asset = asset_name()?;
    let client = reqwest::Client::builder()
        .user_agent("pulse-cli")
        .timeout(Duration::from_secs(120))
        .build()?;

    let download_url = release
        .assets
        .iter()
        .find(|a| a.name == expected_asset)
        .map(|a| a.browser_download_url.clone())
        .unwrap_or_else(|| {
            format!(
                "https://github.com/DEMON-dev911/Pulse-CLI/releases/latest/download/{expected_asset}"
            )
        });

    println!("Downloading {expected_asset}...");
    let bytes = client
        .get(&download_url)
        .send()
        .await
        .context("downloading the release asset")?
        .error_for_status()
        .context("release asset download failed")?
        .bytes()
        .await
        .context("reading downloaded release asset")?;

    // Check SHA-256 against SHA256SUMS.txt if available
    let checksum_url = release
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .map(|a| a.browser_download_url.clone())
        .unwrap_or_else(|| {
            "https://github.com/DEMON-dev911/Pulse-CLI/releases/latest/download/SHA256SUMS.txt"
                .to_string()
        });

    if let Ok(resp) = client.get(&checksum_url).send().await {
        if resp.status().is_success() {
            if let Ok(sums) = resp.text().await {
                for line in sums.lines() {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 2 && parts[1].ends_with(expected_asset) {
                        let expected_hash = parts[0];
                        let actual_hash = sha256_hex(&bytes);
                        if !actual_hash.eq_ignore_ascii_case(expected_hash) {
                            bail!(
                                "SHA-256 checksum verification failed for {expected_asset}!\nExpected: {expected_hash}\nActual:   {actual_hash}"
                            );
                        }
                        println!("✓ Checksum verified (SHA-256: {}...)", &actual_hash[..12]);
                        break;
                    }
                }
            }
        }
    }

    let binary = binary_from_archive(expected_asset, &bytes)?;
    let executable = std::env::current_exe().context("locating the current executable")?;

    // If force updating same version, verify whether binary actually changed
    if !remote_is_newer {
        if let Ok(current_bytes) = std::fs::read(&executable) {
            if sha256_hex(&current_bytes) == sha256_hex(&binary) {
                println!("Current binary is already identical to latest release.");
                return Ok(());
            }
        }
    }

    install_binary(&binary, &executable)?;
    let version_display = if release.tag_name == "latest" {
        "latest release"
    } else {
        &release.tag_name
    };
    println!(
        "Updated Pulse CLI to {version_display}! All API keys, settings, and memories preserved."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_release_versions_numerically() {
        assert!(version_is_newer("v5.10.0", "5.9.9"));
        assert!(version_is_newer("v5.0.1", "5.0.0"));
        assert!(!version_is_newer("v5.0.0", "5.0.0"));
        assert!(!version_is_newer("v4.9.9", "5.0.0"));
    }

    #[test]
    fn computes_sha256_hex() {
        let hash = sha256_hex(b"pulse");
        assert_eq!(hash.len(), 64);
    }
}

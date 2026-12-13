//! GoXLR Desk's own updates: the newest release on GitHub, and on Windows, installing it from the
//! app. The installer is downloaded, checked against the release's SHA256SUMS, and run silently
//! (it asks for administrator rights): it closes GoXLR Desk, installs, and starts it again.

use crate::VERSION;
use anyhow::{Context, Result, anyhow, bail};
use goxlr_ipc::AppRelease;
use log::{debug, info, warn};
use reqwest::{Client, ClientBuilder, StatusCode};
use std::time::Duration;
use tokio::sync::mpsc::Sender;

const LATEST_RELEASE: &str = "https://api.github.com/repos/powange/goxlr-desk/releases/latest";
const SUMS_FILE: &str = "SHA256SUMS";

/// Checked at startup, then once a day
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// What the background tasks report to the worker
pub enum AppUpdateMessage {
    Latest(LatestRelease),
    Progress(u8),
    Installing,
    Failed(String),
}

/// The newest release, with what's needed to install it
#[derive(Clone, Debug)]
pub struct LatestRelease {
    pub release: AppRelease,
    /// This platform's installer, when the release has one: (file name, download URL)
    installer: Option<(String, String)>,
    sums: Option<String>,
}

impl LatestRelease {
    pub fn installable(&self) -> bool {
        supported() && self.release.newer && self.installer.is_some() && self.sums.is_some()
    }
}

/// Only the Windows installer can update in place (Linux packages go through the package manager)
pub fn supported() -> bool {
    cfg!(target_os = "windows")
}

fn client(timeout: Duration) -> Result<Client> {
    Ok(ClientBuilder::new()
        // GitHub's API refuses requests without one
        .user_agent(format!("GoXLR-Desk/{VERSION}"))
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(timeout)
        .build()?)
}

pub async fn check(sender: Sender<AppUpdateMessage>) {
    match fetch_latest().await {
        Ok(latest) => {
            debug!(
                "Latest GoXLR Desk release: {} (newer: {})",
                latest.release.version, latest.release.newer
            );
            let _ = sender.send(AppUpdateMessage::Latest(latest)).await;
        }
        // Offline, or GitHub's rate limit: nothing to show, the next check may work
        Err(e) => debug!("Unable to check for a GoXLR Desk update: {e}"),
    }
}

async fn fetch_latest() -> Result<LatestRelease> {
    let response = client(Duration::from_secs(10))?
        .get(LATEST_RELEASE)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?;
    if response.status() != StatusCode::OK {
        bail!("GitHub answered {}", response.status());
    }
    let release: serde_json::Value = response.json().await?;
    parse_release(&release, VERSION, installer_suffix())
}

/// The installer's name is 'goxlr-desk-<version><suffix>'
fn installer_suffix() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "-arm64.exe"
    } else {
        ".exe"
    }
}

fn parse_release(
    release: &serde_json::Value,
    current: &str,
    suffix: &str,
) -> Result<LatestRelease> {
    let tag = release["tag_name"]
        .as_str()
        .ok_or_else(|| anyhow!("Release without a tag"))?;
    let version = tag.trim_start_matches('v').to_string();
    let page = release["html_url"].as_str().unwrap_or_default().to_string();

    let mut installer = None;
    let mut sums = None;
    let installer_name = format!("goxlr-desk-{version}{suffix}");
    for asset in release["assets"].as_array().into_iter().flatten() {
        let (Some(name), Some(url)) = (
            asset["name"].as_str(),
            asset["browser_download_url"].as_str(),
        ) else {
            continue;
        };
        if name == installer_name {
            installer = Some((name.to_string(), url.to_string()));
        } else if name == SUMS_FILE {
            sums = Some(url.to_string());
        }
    }

    Ok(LatestRelease {
        release: AppRelease {
            newer: is_newer(&version, current),
            version,
            page,
        },
        installer,
        sums,
    })
}

/// Compares dotted versions number by number ('1.0.10' is newer than '1.0.9')
fn is_newer(candidate: &str, current: &str) -> bool {
    let parse = |version: &str| -> Vec<u64> {
        version
            .split(['.', '-', '+'])
            .map_while(|part| part.parse().ok())
            .collect()
    };
    let (candidate, current) = (parse(candidate), parse(current));
    if candidate.is_empty() {
        return false;
    }
    let length = candidate.len().max(current.len());
    for index in 0..length {
        let a = candidate.get(index).copied().unwrap_or(0);
        let b = current.get(index).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

/// Downloads, checks and starts the installer, reporting how it goes
pub async fn install(latest: LatestRelease, sender: Sender<AppUpdateMessage>) {
    let message = match download_and_run(&latest, &sender).await {
        Ok(()) => AppUpdateMessage::Installing,
        Err(e) => {
            warn!("GoXLR Desk update failed: {e:#}");
            AppUpdateMessage::Failed(format!("{e:#}"))
        }
    };
    let _ = sender.send(message).await;
}

async fn download_and_run(latest: &LatestRelease, sender: &Sender<AppUpdateMessage>) -> Result<()> {
    use futures_util::StreamExt;
    use std::io::Write;

    let (Some((name, url)), Some(sums_url)) = (&latest.installer, &latest.sums) else {
        bail!("This release has no installer for this computer");
    };

    // The expected checksum first: no point downloading what can't be checked
    let client = client(Duration::from_secs(30))?;
    let sums = client
        .get(sums_url)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let expected =
        expected_sha256(&sums, name).ok_or_else(|| anyhow!("{SUMS_FILE} doesn't list {name}"))?;

    let dir = crate::firmware::firmware_update::private_download_dir()?;
    let path = dir.join(name);
    info!(
        "Downloading GoXLR Desk {} from {}",
        latest.release.version, url
    );

    let response = client.get(url).send().await?.error_for_status()?;
    let size = response.content_length();
    let mut file = std::fs::File::create(&path)?;
    let mut stream = response.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut last_percent = 0;
    while let Some(bytes) = stream.next().await {
        let bytes = bytes?;
        file.write_all(&bytes)?;
        downloaded += bytes.len() as u64;
        if let Some(size) = size.filter(|size| *size > 0) {
            let percent = ((downloaded.min(size) * 100) / size) as u8;
            if percent != last_percent {
                last_percent = percent;
                let _ = sender.send(AppUpdateMessage::Progress(percent)).await;
            }
        }
    }
    file.flush()?;
    drop(file);
    if let Some(size) = size
        && downloaded != size
    {
        bail!("Download incomplete ({downloaded} of {size} bytes)");
    }

    let actual = crate::firmware::firmware_update::sha256_of(&path)?;
    if actual != expected {
        let _ = std::fs::remove_file(&path);
        bail!("The downloaded installer doesn't match {SUMS_FILE} (SHA-256 {actual})");
    }
    info!("Installer checked, starting it");

    tokio::task::spawn_blocking(move || run_installer(&path))
        .await
        .context("The installer couldn't be started")?
}

/// The checksum of a file in a 'sha256sum' listing ('<hash>  <name>', or '<hash> *<name>')
fn expected_sha256(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.trim().split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name && hash.len() == 64).then(|| hash.to_lowercase())
    })
}

/// Runs the installer silently. Windows asks for administrator rights first (the installer
/// requires them): turning that down is reported as a failure.
#[cfg(target_os = "windows")]
fn run_installer(path: &std::path::Path) -> Result<()> {
    use widestring::U16CString;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;

    let verb = U16CString::from_str("runas")?;
    let file = U16CString::from_os_str(path.as_os_str())?;
    // /S: silent, with the choices of the last install. /RESTART: starts GoXLR Desk once done.
    let parameters = U16CString::from_str("/S /RESTART")?;
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR(parameters.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // Above 32 is success; ERROR_CANCELLED (1223) or access denied when the request is declined
    let code = result.0 as isize;
    if code <= 32 {
        bail!("Windows didn't start the installer (administrator rights declined?), code {code}");
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn run_installer(_path: &std::path::Path) -> Result<()> {
    bail!("Updating from the app is only available on Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("1.0.2", "1.0.1"));
        assert!(is_newer("1.0.10", "1.0.9"));
        assert!(is_newer("1.1", "1.0.5"));
        assert!(!is_newer("1.0.1", "1.0.1"));
        assert!(!is_newer("1.0.0", "1.0.1"));
        assert!(!is_newer("garbage", "1.0.1"));
    }

    #[test]
    fn sums() {
        let hash = "a".repeat(64);
        let sums = format!(
            "{hash}  goxlr-desk-1.0.2.exe\n{}  goxlr-desk-1.0.2-arm64.exe\n",
            "b".repeat(64)
        );
        assert_eq!(expected_sha256(&sums, "goxlr-desk-1.0.2.exe"), Some(hash));
        assert_eq!(
            expected_sha256(&sums, "goxlr-desk-1.0.2-arm64.exe"),
            Some("b".repeat(64))
        );
        assert_eq!(expected_sha256(&sums, "other.exe"), None);
        assert_eq!(
            expected_sha256(&format!("{} *x.exe", "C".repeat(64)), "x.exe"),
            Some("c".repeat(64))
        );
    }

    #[test]
    fn release() {
        let release = serde_json::json!({
            "tag_name": "v1.0.2",
            "html_url": "https://github.com/powange/goxlr-desk/releases/tag/v1.0.2",
            "assets": [
                {"name": "goxlr-desk-1.0.2.exe", "browser_download_url": "https://example/x64"},
                {"name": "goxlr-desk-1.0.2-arm64.exe", "browser_download_url": "https://example/arm"},
                {"name": "SHA256SUMS", "browser_download_url": "https://example/sums"},
            ]
        });
        let latest = parse_release(&release, "1.0.1", ".exe").unwrap();
        assert_eq!(latest.release.version, "1.0.2");
        assert!(latest.release.newer);
        assert_eq!(latest.installer.as_ref().unwrap().1, "https://example/x64");
        let latest = parse_release(&release, "1.0.1", "-arm64.exe").unwrap();
        assert_eq!(latest.installer.as_ref().unwrap().1, "https://example/arm");
        assert_eq!(latest.sums.as_deref(), Some("https://example/sums"));
        assert!(
            !parse_release(&release, "1.0.2", ".exe")
                .unwrap()
                .release
                .newer
        );
    }
}

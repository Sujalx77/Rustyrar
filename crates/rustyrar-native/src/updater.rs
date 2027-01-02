use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

const REPO_API_LATEST: &str = "https://api.github.com/repos/Sujalx77/Rustyrar/releases/latest";
const ALLOWED_DOWNLOAD_PREFIX: &str = "https://github.com/Sujalx77/Rustyrar/";
/// Asset that holds the SHA-256 of every file in the release.
const CHECKSUMS_ASSET: &str = "sha256sums.txt";

/// Finds the SHA-256 line of one file in a `sha256sum` list. The line looks like
/// `hash  RustyRAR-v1.0.0-windows-x64-setup.exe`.
fn find_checksum(checksums: &str, file_name: &str) -> Option<String> {
    let wanted = file_name.to_ascii_lowercase();
    checksums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        if name.eq_ignore_ascii_case(&wanted) && hash.len() == 64 {
            Some(hash.to_ascii_lowercase())
        } else {
            None
        }
    })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub notes: String,
    pub installer_url: Option<String>,
    pub installer_name: Option<String>,
    pub installer_size: Option<u64>,
    /// Link to the SHA-256 list of the release, when the release has one.
    pub checksums_url: Option<String>,
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches('v').trim_start_matches('V');
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_semver(latest), parse_semver(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

#[cfg(windows)]
pub fn check_for_update() -> Result<UpdateInfo, String> {
    let resp = ureq::get(REPO_API_LATEST)
        .set("User-Agent", "RustyRAR")
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(12))
        .call()
        .map_err(|e| format!("update check failed: {e}"))?;

    let raw = resp
        .into_string()
        .map_err(|e| format!("invalid release metadata: {e}"))?;
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    let json: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid release metadata: {e}"))?;

    let tag = json["tag_name"]
        .as_str()
        .ok_or_else(|| "release tag missing".to_owned())?;
    let latest_version = tag.trim_start_matches('v').trim_start_matches('V').to_owned();
    let release_url = json["html_url"]
        .as_str()
        .unwrap_or("https://github.com/Sujalx77/Rustyrar/releases")
        .to_owned();
    let notes = json["body"].as_str().unwrap_or("").trim().to_owned();

    let mut installer_url = None;
    let mut installer_name = None;
    let mut installer_size = None;
    let mut checksums_url = None;
    if let Some(assets) = json["assets"].as_array() {
        for a in assets {
            if let Some(name) = a["name"].as_str() {
                let lower = name.to_lowercase();
                if lower == CHECKSUMS_ASSET {
                    checksums_url = a["browser_download_url"].as_str().map(str::to_owned);
                } else if lower.ends_with("-setup.exe") && lower.contains("windows") {
                    if let Some(url) = a["browser_download_url"].as_str() {
                        installer_url = Some(url.to_owned());
                        installer_name = Some(name.to_owned());
                        installer_size = a["size"].as_u64();
                    }
                }
            }
        }
    }

    let current = current_version().to_owned();
    let update_available = is_newer(&latest_version, &current);

    Ok(UpdateInfo {
        current_version: current,
        latest_version,
        update_available,
        release_url,
        notes,
        installer_url,
        installer_name,
        installer_size,
        checksums_url,
    })
}

#[cfg(not(windows))]
pub fn check_for_update() -> Result<UpdateInfo, String> {
    Ok(UpdateInfo {
        current_version: current_version().to_owned(),
        latest_version: current_version().to_owned(),
        update_available: false,
        release_url: "https://github.com/Sujalx77/Rustyrar/releases".to_owned(),
        notes: String::new(),
        installer_url: None,
        installer_name: None,
        installer_size: None,
        checksums_url: None,
    })
}

/// Folder that holds a downloaded update until the user runs it. It is a normal
/// folder on disk, not Temp: antivirus programs treat an executable in Temp that
/// runs by itself as malware.
#[cfg(windows)]
fn update_folder() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|base| PathBuf::from(base).join("RustyRAR").join("updates"))
        .unwrap_or_else(std::env::temp_dir)
}

/// Downloads the installer with a normal HTTPS request (no PowerShell), checks
/// its SHA-256 against the published list, and starts it with its normal window.
#[cfg(windows)]
pub fn download_and_launch_installer(
    installer_url: &str,
    installer_name: &str,
    checksums_url: Option<&str>,
) -> Result<PathBuf, String> {
    if !installer_url.starts_with(ALLOWED_DOWNLOAD_PREFIX) {
        return Err("refusing to download update from untrusted URL".to_owned());
    }
    if let Some(url) = checksums_url {
        if !url.starts_with(ALLOWED_DOWNLOAD_PREFIX) {
            return Err("refusing to read checksums from an untrusted URL".to_owned());
        }
    }
    let safe_name = PathBuf::from(installer_name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| n.to_lowercase().ends_with(".exe"))
        .ok_or_else(|| "invalid installer filename".to_owned())?;

    let folder = update_folder();
    std::fs::create_dir_all(&folder)
        .map_err(|e| format!("cannot make the update folder: {e}"))?;
    let dest = folder.join(&safe_name);

    // A missing or stale file from an older try must not be started.
    let _ = std::fs::remove_file(&dest);

    // Download the installer over HTTPS without PowerShell.
    let resp = ureq::get(installer_url)
        .set("User-Agent", "RustyRAR")
        .timeout(Duration::from_secs(300))
        .call()
        .map_err(|e| format!("update download failed: {e}"))?;

    let mut reader = resp.into_reader();
    let actual = {
        let mut file = std::fs::File::create(&dest)
            .map_err(|e| format!("cannot create the update file: {e}"))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| format!("update download failed: {e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| format!("cannot write the update file: {e}"))?;
            hasher.update(&buf[..n]);
        }
        file.flush()
            .map_err(|e| format!("cannot write the update file: {e}"))?;
        // Close the file before the installer is started. Windows does not start an
        // executable while this process still has a write handle on it.
        drop(file);
        format!("{:x}", hasher.finalize())
    };
    if !dest.is_file() {
        return Err("update download failed: the file is missing".to_owned());
    }

    // Check the file against the published SHA-256 before it runs.
    if let Some(url) = checksums_url {
        let text = ureq::get(url)
            .set("User-Agent", "RustyRAR")
            .timeout(Duration::from_secs(60))
            .call()
            .map_err(|e| format!("cannot read checksums: {e}"))?
            .into_string()
            .map_err(|e| format!("cannot read checksums: {e}"))?;
        let Some(expected) = find_checksum(&text, &safe_name) else {
            let _ = std::fs::remove_file(&dest);
            return Err("the release has no checksum for this file".to_owned());
        };
        if actual != expected {
            let _ = std::fs::remove_file(&dest);
            return Err("the update file does not match the published checksum".to_owned());
        }
    }

    // Start the installer with its normal windows. The user sees every step. A virus
    // scanner can keep the new file busy for a short time, so try again when Windows
    // says that the file is in use.
    start_with_retry(|| Command::new(&dest).spawn())
        .map_err(|e| format!("cannot start the installer: {e}"))?;
    Ok(dest)
}

/// Windows error for a file that another process still has open.
#[cfg(windows)]
const FILE_IN_USE: i32 = 32;
#[cfg(windows)]
const START_ATTEMPTS: usize = 5;
#[cfg(windows)]
const START_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Runs `start`. It tries again when Windows says that the file is in use.
#[cfg(windows)]
fn start_with_retry<T>(mut start: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut attempt = 1;
    loop {
        match start() {
            Err(e) if e.raw_os_error() == Some(FILE_IN_USE) && attempt < START_ATTEMPTS => {
                attempt += 1;
                std::thread::sleep(START_RETRY_DELAY);
            }
            other => return other,
        }
    }
}

#[cfg(not(windows))]
pub fn download_and_launch_installer(
    _url: &str,
    _name: &str,
    _checksums: Option<&str>,
) -> Result<PathBuf, String> {
    Err("one-click update is currently supported on Windows only".to_owned())
}

/// Open a URL in the user's default browser. Used for the manual download button.
#[cfg(windows)]
pub fn open_url(url: &str) {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return;
    }
    let _ = Command::new("explorer").arg(url).spawn();
}

#[cfg(not(windows))]
pub fn open_url(_url: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_line_is_found_by_name() {
        let list = "aaaabbbbccccddddeeeeffff0000111122223333444455556666777788889999  other.exe\n\
                   0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  RustyRAR-v0.3.13-windows-x64-setup.exe\n";
        assert_eq!(
            find_checksum(list, "RustyRAR-v0.3.13-windows-x64-setup.exe").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(find_checksum(list, "missing.exe"), None);
    }

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer("0.3.0", "0.2.0"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
    }

    #[cfg(windows)]
    #[test]
    fn installer_start_retries_while_the_file_is_in_use() {
        let mut tries = 0;
        let ok = start_with_retry(|| {
            tries += 1;
            if tries < 3 {
                Err(std::io::Error::from_raw_os_error(FILE_IN_USE))
            } else {
                Ok(tries)
            }
        });
        assert_eq!(ok.unwrap(), 3);

        let mut tries = 0;
        let err = start_with_retry(|| -> std::io::Result<()> {
            tries += 1;
            Err(std::io::Error::from_raw_os_error(FILE_IN_USE))
        });
        assert_eq!(tries, START_ATTEMPTS);
        assert_eq!(err.unwrap_err().raw_os_error(), Some(FILE_IN_USE));

        let mut tries = 0;
        let err = start_with_retry(|| -> std::io::Result<()> {
            tries += 1;
            Err(std::io::Error::from_raw_os_error(2))
        });
        assert_eq!(tries, 1);
        assert_eq!(err.unwrap_err().raw_os_error(), Some(2));
    }
}

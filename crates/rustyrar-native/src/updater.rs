use crate::i18n::{tr, trf};
use serde::Serialize;
use std::path::PathBuf;
use std::process::Command;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const REPO_API_LATEST: &str = "https://api.github.com/repos/Sujalx77/Rustyrar/releases/latest";
const ALLOWED_DOWNLOAD_PREFIX: &str = "https://github.com/Sujalx77/Rustyrar/";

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
    let ps_script = format!(
        "[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); \
         $ProgressPreference='SilentlyContinue'; \
         $r=Invoke-WebRequest -Uri '{REPO_API_LATEST}' -Headers @{{'User-Agent'='RustyRAR';'Accept'='application/vnd.github+json'}} -UseBasicParsing -TimeoutSec 12; \
         [Console]::Out.Write($r.Content)"
    );

    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| trf("failed to launch update check: {0}", &[&e]))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(trf("update check failed: {0}", &[&stderr.trim()]));
    }

    let raw = String::from_utf8_lossy(&out.stdout);
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    let json: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| trf("invalid release metadata: {0}", &[&e]))?;

    let tag = json["tag_name"]
        .as_str()
        .ok_or_else(|| tr("release tag missing").to_owned())?;
    let latest_version = tag.trim_start_matches('v').trim_start_matches('V').to_owned();
    let release_url = json["html_url"]
        .as_str()
        .unwrap_or("https://github.com/Sujalx77/Rustyrar/releases")
        .to_owned();
    let notes = json["body"].as_str().unwrap_or("").trim().to_owned();

    let mut installer_url = None;
    let mut installer_name = None;
    let mut installer_size = None;
    if let Some(assets) = json["assets"].as_array() {
        for a in assets {
            if let Some(name) = a["name"].as_str() {
                let lower = name.to_lowercase();
                if lower.ends_with("-setup.exe") && lower.contains("windows") {
                    if let Some(url) = a["browser_download_url"].as_str() {
                        installer_url = Some(url.to_owned());
                        installer_name = Some(name.to_owned());
                        installer_size = a["size"].as_u64();
                        break;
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
    })
}

#[cfg(windows)]
pub fn download_and_launch_installer(
    installer_url: &str,
    installer_name: &str,
) -> Result<(), String> {
    if !installer_url.starts_with(ALLOWED_DOWNLOAD_PREFIX) {
        return Err(tr("refusing to download update from untrusted URL").to_owned());
    }
    let safe_name = PathBuf::from(installer_name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| n.to_lowercase().ends_with(".exe"))
        .ok_or_else(|| tr("invalid installer filename").to_owned())?;

    let temp_path = std::env::temp_dir().join(&safe_name);
    let temp_str = temp_path.to_string_lossy().replace('\'', "''");
    let url_esc = installer_url.replace('\'', "''");

    let dl_script = format!(
        "$ProgressPreference='SilentlyContinue'; \
         Invoke-WebRequest -Uri '{url_esc}' -OutFile '{temp_str}' -UseBasicParsing -TimeoutSec 180"
    );
    let dl = Command::new("powershell.exe")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &dl_script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| trf("failed to download update: {0}", &[&e]))?;

    if !dl.status.success() || !temp_path.exists() {
        let stderr = String::from_utf8_lossy(&dl.stderr);
        return Err(trf("update download failed: {0}", &[&stderr.trim()]));
    }

    let relaunch_exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
        .replace('\'', "''");

    // Wait briefly for current process to exit, run silent installer in-place, relaunch updated app, clean up temp file.
    let helper = format!(
        "Start-Sleep -Milliseconds 900; \
         $p = Start-Process -FilePath '{temp_str}' -ArgumentList '/S' -Wait -PassThru; \
         Remove-Item -LiteralPath '{temp_str}' -Force -ErrorAction SilentlyContinue; \
         if ($p.ExitCode -eq 0 -and (Test-Path -LiteralPath '{relaunch_exe}')) {{ Start-Process -FilePath '{relaunch_exe}' }}"
    );
    Command::new("powershell.exe")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &helper])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| trf("failed to start updater: {0}", &[&e]))?;

    Ok(())
}

#[cfg(not(windows))]
pub fn download_and_launch_installer(_url: &str, _name: &str) -> Result<(), String> {
    Err("one-click update is currently supported on Windows only".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_works() {
        assert!(is_newer("0.3.0", "0.2.0"));
        assert!(is_newer("v1.0.0", "0.9.9"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
    }
}

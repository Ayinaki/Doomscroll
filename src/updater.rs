//! Lightweight GitHub Releases update checker and installer launcher.

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use anyhow::Context;
use serde_json::Value;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/Ayinaki/Doomscroll/releases/latest";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub version: String,
    pub tag: String,
    pub asset_name: String,
    pub download_url: String,
}

fn http_agent(global_timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(global_timeout))
        .http_status_as_error(false)
        .build()
        .new_agent()
}

fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let mut parts = trimmed.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch_str = parts.next().unwrap_or("0");
    if patch_str.contains('-') || parts.next().is_some() {
        return None;
    }
    let patch = patch_str.parse().ok()?;
    Some((major, minor, patch))
}

/// Parses a GitHub Releases API response and returns an update only when the
/// release is published, strictly newer than `current`, and ships an Inno Setup exe.
pub fn parse_release(json: &Value, current: &str) -> Option<AvailableUpdate> {
    if json.get("draft").and_then(Value::as_bool).unwrap_or(false)
        || json.get("prerelease").and_then(Value::as_bool).unwrap_or(false)
    {
        return None;
    }
    let tag = json.get("tag_name").and_then(Value::as_str)?;
    let remote = parse_semver(tag)?;
    let local = parse_semver(current)?;
    if remote <= local {
        return None;
    }
    let asset = json
        .get("assets")
        .and_then(Value::as_array)?
        .iter()
        .find(|a| {
            a.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.starts_with("Doomscroll-Setup-") && n.ends_with(".exe"))
        })?;
    let asset_name = asset.get("name")?.as_str()?.to_owned();
    let download_url = asset.get("browser_download_url")?.as_str()?.to_owned();
    if !download_url.starts_with("https://") {
        return None;
    }
    Some(AvailableUpdate {
        version: tag.strip_prefix('v').unwrap_or(tag).to_owned(),
        tag: tag.to_owned(),
        asset_name,
        download_url,
    })
}

/// Checks GitHub for a newer release. Returns `None` on network errors,
/// rate limits, or when already on the latest version.
pub fn check_latest() -> Option<AvailableUpdate> {
    let agent = http_agent(Duration::from_secs(12));
    let mut resp = agent
        .get(LATEST_RELEASE_URL)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", &format!("doomscroll/{CURRENT_VERSION}"))
        .call()
        .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    let json: Value = serde_json::from_str(&body).ok()?;
    parse_release(&json, CURRENT_VERSION)
}

/// Downloads the installer into the temp directory and starts it detached with
/// Inno Setup flags that close and restart Doomscroll.
pub fn download_and_launch(update: &AvailableUpdate) -> anyhow::Result<PathBuf> {
    let agent = http_agent(Duration::from_secs(180));
    let mut resp = agent
        .get(&update.download_url)
        .header("User-Agent", &format!("doomscroll/{CURRENT_VERSION}"))
        .call()
        .context("could not download update")?;
    if resp.status().as_u16() != 200 {
        anyhow::bail!("update download failed (HTTP {})", resp.status().as_u16());
    }
    let dest = std::env::temp_dir().join(&update.asset_name);
    let tmp = dest.with_extension("exe.part");
    let mut reader = resp.body_mut().as_reader();
    let mut file = std::fs::File::create(&tmp).context("could not create temp installer")?;
    let copied = std::io::copy(&mut reader, &mut file);
    if let Err(err) = copied {
        let _ = std::fs::remove_file(&tmp);
        return Err(err).context("could not save update installer");
    }
    file.flush().context("could not flush update installer")?;
    drop(file);
    std::fs::rename(&tmp, &dest).context("could not finalize update installer")?;

    Command::new(&dest)
        .args(["/CLOSEAPPLICATIONS", "/RESTARTAPPLICATIONS"])
        .spawn()
        .context("could not launch update installer")?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::{parse_release, parse_semver};
    use serde_json::json;

    #[test]
    fn parse_semver_handles_v_prefix_and_rejects_prerelease() {
        assert_eq!(parse_semver("v0.1.2"), Some((0, 1, 2)));
        assert_eq!(parse_semver("1.4"), Some((1, 4, 0)));
        assert_eq!(parse_semver("v0.2.0-rc1"), None);
        assert_eq!(parse_semver("invalid"), None);
    }

    #[test]
    fn parse_release_selects_newer_installer_only() {
        let newer = json!({
            "tag_name": "v0.2.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                { "name": "notes.txt", "browser_download_url": "https://example.com/notes.txt" },
                { "name": "Doomscroll-Setup-0.2.0.exe", "browser_download_url": "https://example.com/Doomscroll-Setup-0.2.0.exe" }
            ]
        });
        let update = parse_release(&newer, "0.1.2").expect("should find update");
        assert_eq!(update.version, "0.2.0");
        assert_eq!(update.asset_name, "Doomscroll-Setup-0.2.0.exe");

        assert!(parse_release(&newer, "0.2.0").is_none());
        assert!(parse_release(&newer, "0.3.0").is_none());

        let pre = json!({
            "tag_name": "v0.3.0",
            "draft": false,
            "prerelease": true,
            "assets": [
                { "name": "Doomscroll-Setup-0.3.0.exe", "browser_download_url": "https://example.com/Doomscroll-Setup-0.3.0.exe" }
            ]
        });
        assert!(parse_release(&pre, "0.1.2").is_none());
    }
}

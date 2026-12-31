//! Static `updates.json` manifest (schema v1) and `(version, build)` comparison.
//!
//! Hosted outside the GitHub Releases API (e.g. `raw.githubusercontent.com` on the `updates` branch
//! or GitHub Pages) to avoid anonymous HTTP 403 rate limits and avoid creating extra releases for
//! platform-specific bugfix builds.

use crate::{parse_version, MAX_ASSET};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

pub const MANIFEST_SCHEMA: u32 = 1;
pub const MAX_MANIFEST_BYTES: usize = 512 * 1024;
pub const DEFAULT_MANIFEST_URL: &str =
    match option_env!("SHADOWLESS_UPDATES_URL") {
        Some(url) => url,
        None => "https://raw.githubusercontent.com/Zefth051/Shadowless/updates/updates.json",
    };

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatesManifest {
    pub schema: u32,
    pub channels: Channels,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channels {
    pub stable: StableChannel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StableChannel {
    #[serde(default)]
    pub windows: Option<WindowsChannelUpdate>,
    #[serde(default)]
    pub linux: Option<LinuxChannelUpdate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetSpec {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaSpec {
    pub from_sha256: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsFileEntry {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub zst_url: String,
    pub zst_sha256: String,
    pub zst_size: u64,
    #[serde(default)]
    pub delta: Option<DeltaSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsFullPackages {
    pub setup: AssetSpec,
    pub portable: AssetSpec,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsChannelUpdate {
    pub version: String,
    pub build: u64,
    pub runtime_epoch: String,
    #[serde(default)]
    pub files: Vec<WindowsFileEntry>,
    pub full: WindowsFullPackages,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxChannelUpdate {
    pub version: String,
    pub build: u64,
    pub full: AssetSpec,
    #[serde(default)]
    pub deltas: Vec<DeltaSpec>,
}

/// Returns true iff `(target_version, target_build)` is strictly newer than `(current_version, current_build)`.
pub fn is_newer(current_version: &str, current_build: u64, target_version: &str, target_build: u64) -> bool {
    let (Some(cur), Some(tgt)) = (parse_version(current_version), parse_version(target_version)) else {
        return false;
    };
    (tgt, target_build) > (cur, current_build)
}

pub fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// HTTPS allowlist for the static `updates.json` manifest itself.
pub fn trusted_manifest_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
    if path.contains(['?', '#', '@']) || url.contains(['\\', ' ', '\n', '\r']) || host.contains(['@', ':']) {
        return false;
    }
    match host {
        "raw.githubusercontent.com" => path.starts_with("Zefth051/Shadowless/"),
        "zefth051.github.io" => path.starts_with("Shadowless/"),
        "github.com" => path.starts_with("Zefth051/Shadowless/"),
        _ => false,
    }
}

/// HTTPS allowlist for update asset downloads (`.zst`, delta patches, full Setup/Portable/AppImage).
pub fn trusted_asset_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
    if path.contains(['?', '#', '@']) || url.contains(['\\', ' ', '\n', '\r']) || host.contains(['@', ':']) {
        return false;
    }
    match host {
        "github.com" => path.starts_with("Zefth051/Shadowless/releases/download/"),
        "raw.githubusercontent.com" => path.starts_with("Zefth051/Shadowless/"),
        "zefth051.github.io" => path.starts_with("Shadowless/"),
        _ => false,
    }
}

/// Validates a relative install path inside a Windows bundle (no traversal, no drive letters, no absolute paths).
pub fn safe_rel_path(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || raw.contains('\\') || raw.contains(':') || raw.starts_with('/')
        || raw.split('/').any(|part| part.is_empty() || matches!(part, "." | "..")) {
        return None;
    }
    let path = Path::new(raw);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => {
                let text = part.to_str()?;
                let stem = text.split('.').next()?.trim_end().to_ascii_uppercase();
                let port = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
                if part.is_empty() || text.ends_with(['.', ' '])
                    || text.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
                    || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
                    || matches!(port, Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")) {
                    return None;
                }
                out.push(part);
            }
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

#[cfg(test)]
#[test]
fn windows_update_paths_reject_aliases_and_device_names_on_every_platform() {
    for path in ["runtime//core.exe", "runtime/./core.exe", "runtime/core.exe.", "runtime/core.exe ",
        "runtime/NUL.txt", "COM1", "runtime/CONOUT$", "runtime/file?", "runtime/line\n.exe", "runtime/file\0"] {
        assert!(safe_rel_path(path).is_none(), "{path:?}");
    }
    assert_eq!(safe_rel_path("runtime/core.exe"), Some(PathBuf::from("runtime/core.exe")));
}

fn valid_asset(a: &AssetSpec) -> bool {
    trusted_asset_url(&a.url) && valid_sha256(&a.sha256) && a.size > 0 && a.size <= MAX_ASSET
}

fn valid_delta(d: &DeltaSpec) -> bool {
    valid_sha256(&d.from_sha256)
        && trusted_asset_url(&d.url)
        && valid_sha256(&d.sha256)
        && d.size > 0
        && d.size <= MAX_ASSET
}

pub fn valid_windows_entry(entry: &WindowsFileEntry) -> bool {
    safe_rel_path(&entry.path).is_some()
        && valid_sha256(&entry.sha256)
        && entry.size > 0
        && entry.size <= MAX_ASSET
        && trusted_asset_url(&entry.zst_url)
        && valid_sha256(&entry.zst_sha256)
        && entry.zst_size > 0
        && entry.zst_size <= MAX_ASSET
        && entry.delta.as_ref().is_none_or(valid_delta)
}

pub fn valid_windows_update(u: &WindowsChannelUpdate) -> bool {
    parse_version(&u.version).is_some()
        && u.build > 0
        && !u.runtime_epoch.trim().is_empty()
        && valid_asset(&u.full.setup)
        && valid_asset(&u.full.portable)
        && u.files.iter().all(valid_windows_entry)
}

pub fn valid_linux_update(u: &LinuxChannelUpdate) -> bool {
    parse_version(&u.version).is_some()
        && u.build > 0
        && valid_asset(&u.full)
        && u.deltas.iter().all(valid_delta)
}

pub fn parse_manifest(bytes: &[u8]) -> Result<UpdatesManifest, String> {
    let manifest: UpdatesManifest =
        serde_json::from_slice(bytes).map_err(|_| "Invalid updates.json manifest.".to_string())?;
    if manifest.schema != MANIFEST_SCHEMA {
        return Err(format!("Unsupported updates.json schema {}.", manifest.schema));
    }
    Ok(manifest)
}

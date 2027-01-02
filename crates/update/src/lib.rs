//! Update policy ported from the legacy `linux/app/update_service.cpp` without changing it:
//! only `linux-vX.Y.Z` stable releases of the project repository, the exact AppImage asset name, a GitHub-served
//! HTTPS URL, a published `sha256:` digest and a size cap. The installed file is replaced atomically and only after
//! the digest matches; any failure preserves it. The transport is a trait so the policy is testable offline.

pub mod curl;
pub mod manifest;
pub mod windows_patch;
pub mod zstd_patch;

use serde_json::Value;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub const REPOSITORY_PATH: &str = "/Zefth051/Shadowless/releases/download/";
/// Product version this build updates from. This and the next two come from version.env at the repository root.
pub const CURRENT_VERSION: &str = env!("SHADOWLESS_VERSION");
/// Platform-independent internal build number for bugfix updates within the same public version.
pub const CURRENT_BUILD: u64 = parse_number(env!("SHADOWLESS_BUILD_NUMBER"));
/// Windows selective updates need the same epoch: it changes with the third-party files under `runtime/`.
pub const CURRENT_RUNTIME_EPOCH: &str = env!("SHADOWLESS_RUNTIME_EPOCH");
/// Short git commit hash embedded at build time for `report.txt` and About.
pub const GIT_SHORT_HASH: &str = env!("SHADOWLESS_RESOLVED_GIT_HASH");
pub const MAX_ASSET: u64 = 512 * 1024 * 1024;
pub const MAX_PAGES: u32 = 20;
pub const MAX_LIST_BYTES: usize = 2 * 1024 * 1024;

const fn parse_number(text: &str) -> u64 {
    match u64::from_str_radix(text, 10) {
        Ok(number) if number > 0 => number,
        _ => panic!("SHADOWLESS_BUILD_NUMBER in version.env must be a positive number"),
    }
}

/// Human-readable build label for `report.txt` and the About page.
pub fn build_label() -> String {
    format!("{CURRENT_VERSION} (build {CURRENT_BUILD}, {GIT_SHORT_HASH})")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut it = text.split('.');
    let mut part = || it.next().filter(|p| !p.is_empty() && p.len() <= 9 && p.bytes().all(|b| b.is_ascii_digit())).and_then(|p| p.parse().ok());
    let v = (part()?, part()?, part()?);
    it.next().is_none().then_some(v)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsPackageKind {
    Setup,
    Portable,
}

fn asset_name(version: &str) -> String {
    format!("Shadowless-{version}-linux-x86_64.AppImage")
}

pub fn windows_asset_name(version: &str, kind: WindowsPackageKind) -> String {
    match kind {
        WindowsPackageKind::Setup => format!("Shadowless-{version}-Setup-win-x64.exe"),
        WindowsPackageKind::Portable => format!("Shadowless-{version}-Portable-win-x64.zip"),
    }
}

/// `https://github.com/...` without credentials, port, query or fragment.
pub fn trusted_download(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
    host == "github.com" && !path.contains(['?', '#', '@']) && !url.contains(['\\', ' ', '\n', '\r'])
}

fn allowed_redirect(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.contains(['@', ':']) && matches!(host, "github.com" | "release-assets.githubusercontent.com" | "objects.githubusercontent.com")
}

/// Newest eligible Linux release strictly newer than `current` in one page of the GitHub release list.
pub fn newest_linux_release(releases: &Value, current: &str) -> Option<Release> {
    let mut newest: Option<Release> = None;
    let mut best = parse_version(current)?;
    for release in releases.as_array()? {
        let tag = release["tag_name"].as_str().unwrap_or("");
        let Some(version) = tag.strip_prefix("linux-v").filter(|v| parse_version(v).is_some()) else { continue };
        if release["draft"].as_bool().unwrap_or(false) || release["prerelease"].as_bool().unwrap_or(false) {
            continue;
        }
        let number = parse_version(version).unwrap();
        if number <= best {
            continue;
        }
        let name = asset_name(version);
        for asset in release["assets"].as_array().into_iter().flatten() {
            let url = asset["browser_download_url"].as_str().unwrap_or("");
            let digest = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()));
            let size = asset["size"].as_u64().unwrap_or(0);
            if asset["name"].as_str() == Some(name.as_str())
                && trusted_download(url)
                && url.strip_prefix("https://github.com") == Some(format!("{REPOSITORY_PATH}{tag}/{name}").as_str())
                && size > 0 && size <= MAX_ASSET
            {
                if let Some(digest) = digest {
                    newest = Some(Release { version: version.into(), url: url.into(), sha256: digest.to_ascii_lowercase(), size });
                    best = number;
                }
            }
        }
    }
    newest
}

/// Re-validates a caller-supplied selection against the same policy as discovery.
pub fn valid_selection(release: &Release) -> bool {
    parse_version(&release.version).is_some()
        && trusted_download(&release.url)
        && release.url == format!("https://github.com{REPOSITORY_PATH}linux-v{}/{}", release.version, asset_name(&release.version))
        && release.size > 0 && release.size <= MAX_ASSET
        && release.sha256.len() == 64 && release.sha256.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Newest eligible Windows release strictly newer than `current` in one page of the GitHub release list.
/// Matches stable `vX.Y.Z` tags only (ignoring `linux-v*`, drafts and prereleases) with a published `sha256:` digest.
pub fn newest_windows_release(releases: &Value, current: &str, kind: WindowsPackageKind) -> Option<Release> {
    let mut newest: Option<Release> = None;
    let mut best = parse_version(current)?;
    for release in releases.as_array()? {
        let tag = release["tag_name"].as_str().unwrap_or("");
        let Some(version) = tag.strip_prefix('v').filter(|v| parse_version(v).is_some()) else { continue };
        if release["draft"].as_bool().unwrap_or(false) || release["prerelease"].as_bool().unwrap_or(false) {
            continue;
        }
        let number = parse_version(version).unwrap();
        if number <= best {
            continue;
        }
        let name = windows_asset_name(version, kind);
        for asset in release["assets"].as_array().into_iter().flatten() {
            let url = asset["browser_download_url"].as_str().unwrap_or("");
            let digest = asset["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()));
            let size = asset["size"].as_u64().unwrap_or(0);
            if asset["name"].as_str() == Some(name.as_str())
                && trusted_download(url)
                && url.strip_prefix("https://github.com") == Some(format!("{REPOSITORY_PATH}{tag}/{name}").as_str())
                && size > 0 && size <= MAX_ASSET
            {
                if let Some(digest) = digest {
                    newest = Some(Release { version: version.into(), url: url.into(), sha256: digest.to_ascii_lowercase(), size });
                    best = number;
                }
            }
        }
    }
    newest
}

/// Re-validates a caller-supplied Windows selection against the same policy as discovery.
pub fn valid_windows_selection(release: &Release, kind: WindowsPackageKind) -> bool {
    parse_version(&release.version).is_some()
        && trusted_download(&release.url)
        && release.url == format!("https://github.com{REPOSITORY_PATH}v{}/{}", release.version, windows_asset_name(&release.version, kind))
        && release.size > 0 && release.size <= MAX_ASSET
        && release.sha256.len() == 64 && release.sha256.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn sha256_hex(reader: &mut impl Read) -> io::Result<String> {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be,
        0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa,
        0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85,
        0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
        0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f,
        0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut total = 0u64;
    let mut block = Vec::with_capacity(128);
    let mut buffer = vec![0u8; 64 * 1024];
    let compress = |h: &mut [u32; 8], chunk: &[u8]| {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let t1 = hh.wrapping_add(s1).wrapping_add((e & f) ^ (!e & g)).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            hh = g; g = f; f = e; e = d.wrapping_add(t1); d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        for (slot, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(v);
        }
    };
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 { break; }
        total += n as u64;
        block.extend_from_slice(&buffer[..n]);
        let whole = block.len() / 64 * 64;
        for chunk in block[..whole].chunks_exact(64) {
            compress(&mut h, chunk);
        }
        block.drain(..whole);
    }
    block.push(0x80);
    while block.len() % 64 != 56 { block.push(0); }
    block.extend_from_slice(&(total * 8).to_be_bytes());
    for chunk in block.chunks_exact(64) {
        compress(&mut h, chunk);
    }
    Ok(h.iter().map(|v| format!("{v:08x}")).collect())
}

/// Verifies `download` against `digest` and atomically replaces `destination` with it (executable bit added).
/// Returns a user-facing error; on any failure the installed file is untouched.
pub fn install_appimage(destination: &Path, download: &Path, digest: &str) -> Result<(), String> {
    install_appimage_with(destination, download, digest, &mut |_| {})
}

/// The user-visible stages of an install, reported in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Downloading,
    Verifying,
    Installing,
}

fn install_appimage_with(destination: &Path, download: &Path, digest: &str, on_phase: &mut dyn FnMut(Phase)) -> Result<(), String> {
    const NOT_WRITABLE: &str = "The installed AppImage must be a writable regular file, not a symbolic link.";
    #[cfg(unix)]
    const UNSAFE_DIRECTORY: &str = "The AppImage folder must be owned by you and writable only by you.";
    const WRITE_FAILED: &str = "Cannot write the update; the installed AppImage was preserved.";
    const DIGEST_FAILED: &str = "Update SHA-256 verification failed; the installed AppImage was preserved.";
    use std::io::Seek;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

    let dir = destination.parent().filter(|_| destination.is_absolute()).ok_or(NOT_WRITABLE)?;
    let name = destination.file_name().ok_or(NOT_WRITABLE)?;
    #[cfg(unix)]
    let directory = {
        let directory = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir).map_err(|_| UNSAFE_DIRECTORY)?;
        let metadata = directory.metadata().map_err(|_| UNSAFE_DIRECTORY)?;
        // SAFETY: geteuid takes no arguments and cannot fail.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(UNSAFE_DIRECTORY.into());
        }
        directory
    };
    // Resolve every destination operation against the checked directory, even if an ancestor moves.
    #[cfg(target_os = "linux")]
    let pinned = {
        use std::os::fd::AsRawFd;
        std::path::PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
    };
    #[cfg(target_os = "linux")]
    let dir = pinned.as_path();
    let destination = dir.join(name);
    let meta = std::fs::symlink_metadata(&destination).map_err(|_| NOT_WRITABLE)?;
    if !meta.is_file() || meta.permissions().readonly() {
        return Err(NOT_WRITABLE.into());
    }
    let mut source = std::fs::File::open(download).map_err(|_| "Cannot read the downloaded AppImage.".to_string())?;
    let size = source.metadata().map_err(|_| "Cannot read the downloaded AppImage.".to_string())?.len();
    if size == 0 || size > MAX_ASSET {
        return Err("Cannot read the downloaded AppImage.".into());
    }
    on_phase(Phase::Verifying);
    let digest = digest.to_ascii_lowercase();
    if sha256_hex(&mut source).map_err(|_| "Cannot read the downloaded AppImage.")? != digest {
        return Err(DIGEST_FAILED.into());
    }
    on_phase(Phase::Installing);
    let temp = dir.join(format!(".{}.update-{}", name.to_string_lossy(), std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut target = options.open(&temp).map_err(|_| WRITE_FAILED)?;
    let result = (|| -> Result<(), &str> {
        #[cfg(unix)]
        target.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(|_| WRITE_FAILED)?;
        source.rewind().map_err(|_| WRITE_FAILED)?;
        let copied = io::copy(&mut source.take(size + 1), &mut target).map_err(|_| WRITE_FAILED)?;
        if copied != size {
            return Err(WRITE_FAILED);
        }
        target.rewind().map_err(|_| WRITE_FAILED)?;
        if sha256_hex(&mut target).map_err(|_| WRITE_FAILED)? != digest {
            return Err(DIGEST_FAILED);
        }
        #[cfg(unix)]
        target.set_permissions(std::fs::Permissions::from_mode((meta.permissions().mode() | 0o100) & 0o7777))
            .map_err(|_| WRITE_FAILED)?;
        target.sync_all().map_err(|_| WRITE_FAILED)?;
        std::fs::rename(&temp, &destination).map_err(|_| WRITE_FAILED)
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum FetchError {
    Http(u16),
    Tls(String),
    Other(String),
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    pub next_page: bool,
    pub redirect: Option<String>,
}

/// One HTTPS GET with no automatic redirects; `max_bytes` bounds the body.
pub trait Transport {
    fn get(&self, url: &str, max_bytes: usize, accept_json: bool) -> Result<Response, FetchError>;
}

pub fn failure_message(error: &FetchError) -> String {
    match error {
        FetchError::Http(code @ (403 | 429)) => format!("GitHub refused the update check (HTTP {code}). The public API may be rate-limited; wait and try again."),
        FetchError::Http(code) => format!("Cannot check GitHub releases (HTTP {code})."),
        FetchError::Tls(detail) => format!("The update check failed during TLS verification. Check the system clock and trusted certificates. {detail}"),
        FetchError::Other(detail) => format!("Cannot check GitHub releases: {detail}"),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    Available(Release),
    UpToDate,
    Failed(String),
}

pub fn check(transport: &dyn Transport, current: &str) -> Check {
    check_with(transport, current, newest_linux_release)
}

pub fn check_windows(transport: &dyn Transport, current: &str, kind: WindowsPackageKind) -> Check {
    check_with(transport, current, |list, floor| newest_windows_release(list, floor, kind))
}

fn check_with(transport: &dyn Transport, current: &str, pick: impl Fn(&Value, &str) -> Option<Release>) -> Check {
    let mut newest: Option<Release> = None;
    for page in 1..=MAX_PAGES {
        let url = format!("https://api.github.com/repos/Zefth051/Shadowless/releases?per_page=100&page={page}");
        let response = match transport.get(&url, MAX_LIST_BYTES, true) {
            Ok(r) if r.status == 200 => r,
            Ok(r) => return Check::Failed(failure_message(&FetchError::Http(r.status))),
            Err(e) => return Check::Failed(failure_message(&e)),
        };
        let list = match serde_json::from_slice::<Value>(&response.body) {
            Ok(v) if v.is_array() => v,
            _ => return Check::Failed("GitHub returned an invalid release list.".into()),
        };
        let floor = newest.as_ref().map_or(current, |r| r.version.as_str()).to_owned();
        if let Some(candidate) = pick(&list, &floor) {
            newest = Some(candidate);
        }
        if !response.next_page {
            return newest.map_or(Check::UpToDate, Check::Available);
        }
    }
    Check::Failed("Too many release pages; open GitHub Releases to check manually.".into())
}

fn download_release_bytes(
    transport: &dyn Transport,
    release: &Release,
    fail_msg: &str,
    on_phase: &mut dyn FnMut(Phase),
) -> Result<Vec<u8>, String> {
    on_phase(Phase::Downloading);
    let mut url = release.url.clone();
    let mut body = None;
    for _ in 0..5 {
        match transport.get(&url, release.size as usize, false) {
            Ok(r) if r.status == 200 => { body = Some(r.body); break; }
            Ok(r) if matches!(r.status, 301 | 302 | 303 | 307 | 308) => match r.redirect {
                Some(next) if allowed_redirect(&next) => url = next,
                _ => return Err(fail_msg.into()),
            },
            _ => return Err(fail_msg.into()),
        }
    }
    body.filter(|b| b.len() as u64 == release.size).ok_or_else(|| fail_msg.into())
}

/// Downloads a validated release (following only allow-listed HTTPS redirects) into `scratch`, then installs it.
pub fn download_and_install(transport: &dyn Transport, release: &Release, appimage: &Path, scratch: &Path) -> Result<(), String> {
    download_and_install_with(transport, release, appimage, scratch, &mut |_| {})
}

/// [`download_and_install`] reporting each [`Phase`] as it starts.
pub fn download_and_install_with(
    transport: &dyn Transport,
    release: &Release,
    appimage: &Path,
    scratch: &Path,
    on_phase: &mut dyn FnMut(Phase),
) -> Result<(), String> {
    if !valid_selection(release) {
        return Err("Invalid update selection.".into());
    }
    let body = download_release_bytes(
        transport,
        release,
        "Update download failed; the installed AppImage was preserved.",
        on_phase,
    )?;
    let file = scratch.join(format!("shadowless-update-{}.download", std::process::id()));
    // The scratch folder can be the shared temp dir: create the file exclusively (never through a planted symlink or
    // into someone else's file) and private to the user.
    let written = (|| -> io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(&file)?;
        out.write_all(&body)?;
        out.sync_all()
    })();
    if written.is_err() {
        // Only remove what this call created; an existing entry (e.g. a planted link) is left alone.
        if !matches!(&written, Err(e) if e.kind() == io::ErrorKind::AlreadyExists) {
            let _ = std::fs::remove_file(&file);
        }
        return Err("Cannot create a temporary update download.".into());
    }
    let result = install_appimage_with(appimage, &file, &release.sha256, on_phase);
    let _ = std::fs::remove_file(&file);
    result
}

/// Downloads a validated Windows release, verifies its SHA-256 digest before touching disk, and writes it to a new
/// file inside `destination_dir`. Never overwrites an existing file or leaves an unverified file behind.
pub fn download_and_verify_windows_with(
    transport: &dyn Transport,
    release: &Release,
    kind: WindowsPackageKind,
    destination_dir: &Path,
    on_phase: &mut dyn FnMut(Phase),
) -> Result<PathBuf, String> {
    if !valid_windows_selection(release, kind) {
        return Err("Invalid update selection.".into());
    }
    let body = download_release_bytes(
        transport,
        release,
        "Update download failed; your current installation was not modified.",
        on_phase,
    )?;
    on_phase(Phase::Verifying);
    let digest = sha256_hex(&mut &body[..]).map_err(|_| "Cannot verify the downloaded update.".to_string())?;
    if digest != release.sha256.to_ascii_lowercase() {
        return Err("Update SHA-256 verification failed; your current installation was not modified.".into());
    }
    on_phase(Phase::Installing);
    std::fs::create_dir_all(destination_dir)
        .map_err(|_| "Cannot create the update download folder.".to_string())?;
    let base = windows_asset_name(&release.version, kind);
    let (stem, ext) = base.rsplit_once('.').unwrap_or((base.as_str(), "bin"));
    for attempt in 0..100u32 {
        let name = if attempt == 0 { base.clone() } else { format!("{stem}-{attempt}.{ext}") };
        let path = destination_dir.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut out) => {
                if out.write_all(&body).and_then(|()| out.sync_all()).is_err() {
                    let _ = std::fs::remove_file(&path);
                    return Err("Cannot write the downloaded update.".into());
                }
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("Cannot write the downloaded update.".into()),
        }
    }
    Err("Cannot write the downloaded update.".into())
}

/// Downloads an asset from a trusted URL (following allowlisted HTTPS redirects) and verifies exact byte length.
pub(crate) fn download_asset_bytes(
    transport: &dyn Transport,
    initial_url: &str,
    expected_size: u64,
    fail_msg: &str,
) -> Result<Vec<u8>, String> {
    if !manifest::trusted_asset_url(initial_url) || expected_size == 0 || expected_size > MAX_ASSET {
        return Err(fail_msg.into());
    }
    let mut url = initial_url.to_owned();
    let mut body = None;
    for _ in 0..5 {
        match transport.get(&url, expected_size as usize, false) {
            Ok(r) if r.status == 200 => { body = Some(r.body); break; }
            Ok(r) if matches!(r.status, 301 | 302 | 303 | 307 | 308) => match r.redirect {
                Some(next) if allowed_redirect(&next) => url = next,
                _ => return Err(fail_msg.into()),
            },
            _ => return Err(fail_msg.into()),
        }
    }
    body.filter(|b| b.len() as u64 == expected_size).ok_or_else(|| fail_msg.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadKind {
    Patch,
    Delta,
    Full,
}

impl DownloadKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Patch => "patch",
            Self::Delta => "delta",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePayload {
    LinuxManifest(manifest::LinuxChannelUpdate),
    WindowsManifest(manifest::WindowsChannelUpdate),
    Legacy(Release),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedUpdate {
    pub version: String,
    pub build: u64,
    pub size: u64,
    pub kind: DownloadKind,
    pub payload: UpdatePayload,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ManifestCheck {
    Available(OfferedUpdate),
    UpToDate,
    Failed(String),
}

fn fetch_manifest(transport: &dyn Transport, manifest_url: &str) -> Result<manifest::UpdatesManifest, String> {
    if !manifest::trusted_manifest_url(manifest_url) {
        return Err("Untrusted update manifest URL.".into());
    }
    let response = transport
        .get(manifest_url, manifest::MAX_MANIFEST_BYTES, true)
        .map_err(|e| failure_message(&e))?;
    if response.status != 200 {
        return Err(failure_message(&FetchError::Http(response.status)));
    }
    manifest::parse_manifest(&response.body)
}

/// Checks the static `updates.json` manifest for Linux `(version, build)` updates, with safe fallback
/// to the legacy GitHub Releases API if the manifest is unreachable or invalid.
pub fn check_manifest_linux(
    transport: &dyn Transport,
    manifest_url: &str,
    current_version: &str,
    current_build: u64,
    appimage: Option<&Path>,
) -> ManifestCheck {
    if let Ok(m) = fetch_manifest(transport, manifest_url) {
        if let Some(linux) = m.channels.stable.linux {
            if manifest::valid_linux_update(&linux) {
                if !manifest::is_newer(current_version, current_build, &linux.version, linux.build) {
                    return ManifestCheck::UpToDate;
                }
                let local_hash = appimage
                    .and_then(|p| std::fs::File::open(p).ok())
                    .and_then(|mut f| sha256_hex(&mut f).ok());
                let matched_delta = local_hash.as_deref().and_then(|h| {
                    linux.deltas.iter().find(|d| d.from_sha256.eq_ignore_ascii_case(h))
                });
                let (size, kind) = match matched_delta {
                    Some(d) => (d.size, DownloadKind::Delta),
                    None => (linux.full.size, DownloadKind::Full),
                };
                return ManifestCheck::Available(OfferedUpdate {
                    version: linux.version.clone(),
                    build: linux.build,
                    size,
                    kind,
                    payload: UpdatePayload::LinuxManifest(linux),
                });
            }
        }
    }
    match check(transport, current_version) {
        Check::Available(r) => ManifestCheck::Available(OfferedUpdate {
            version: r.version.clone(),
            build: 0,
            size: r.size,
            kind: DownloadKind::Full,
            payload: UpdatePayload::Legacy(r),
        }),
        Check::UpToDate => ManifestCheck::UpToDate,
        Check::Failed(msg) => ManifestCheck::Failed(msg),
    }
}

/// Checks the static `updates.json` manifest for Windows `(version, build)` updates, with safe fallback
/// to the legacy GitHub Releases API if the manifest is unreachable or invalid.
pub fn check_manifest_windows(
    transport: &dyn Transport,
    manifest_url: &str,
    current_version: &str,
    current_build: u64,
    pkg_kind: WindowsPackageKind,
    install_dir: Option<&Path>,
    local_runtime_epoch: &str,
) -> ManifestCheck {
    if let Ok(m) = fetch_manifest(transport, manifest_url) {
        if let Some(win) = m.channels.stable.windows {
            if manifest::valid_windows_update(&win) {
                if !manifest::is_newer(current_version, current_build, &win.version, win.build) {
                    return ManifestCheck::UpToDate;
                }
                let full_asset = match pkg_kind {
                    WindowsPackageKind::Setup => &win.full.setup,
                    WindowsPackageKind::Portable => &win.full.portable,
                };
                let (size, kind) = install_dir
                    .and_then(|dir| windows_patch::estimate_windows_download_size(&win, dir, local_runtime_epoch))
                    .filter(|&bytes| bytes > 0 && bytes < full_asset.size)
                    .map(|bytes| (bytes, DownloadKind::Patch))
                    .unwrap_or((full_asset.size, DownloadKind::Full));
                return ManifestCheck::Available(OfferedUpdate {
                    version: win.version.clone(),
                    build: win.build,
                    size,
                    kind,
                    payload: UpdatePayload::WindowsManifest(win),
                });
            }
        }
    }
    match check_windows(transport, current_version, pkg_kind) {
        Check::Available(r) => ManifestCheck::Available(OfferedUpdate {
            version: r.version.clone(),
            build: 0,
            size: r.size,
            kind: DownloadKind::Full,
            payload: UpdatePayload::Legacy(r),
        }),
        Check::UpToDate => ManifestCheck::UpToDate,
        Check::Failed(msg) => ManifestCheck::Failed(msg),
    }
}

/// Installs a Linux manifest update: attempts a `zstd --patch-from` delta over the running AppImage
/// when `from_sha256` matches, verifies final SHA-256, and falls back automatically to the full AppImage
/// if no delta matches or if delta download/patching/verification fails.
pub fn download_and_install_linux_manifest(
    transport: &dyn Transport,
    update: &manifest::LinuxChannelUpdate,
    appimage: &Path,
    scratch: &Path,
    on_phase: &mut dyn FnMut(Phase),
) -> Result<DownloadKind, String> {
    if !manifest::valid_linux_update(update) {
        return Err("Invalid Linux update manifest entry.".into());
    }
    let mut used_kind = DownloadKind::Full;
    let mut final_bytes: Option<Vec<u8>> = None;

    if let Ok(local_bytes) = std::fs::read(appimage) {
        if let Ok(local_hash) = sha256_hex(&mut &local_bytes[..]) {
            if let Some(delta) = update
                .deltas
                .iter()
                .find(|d| d.from_sha256.eq_ignore_ascii_case(&local_hash))
            {
                on_phase(Phase::Downloading);
                if let Ok(delta_bytes) =
                    download_asset_bytes(transport, &delta.url, delta.size, "Delta download failed.")
                {
                    on_phase(Phase::Verifying);
                    let delta_ok = sha256_hex(&mut &delta_bytes[..])
                        .is_ok_and(|h| h.eq_ignore_ascii_case(&delta.sha256));
                    if delta_ok {
                        if let Ok(patched) =
                            zstd_patch::apply_zstd_patch(&local_bytes, &delta_bytes, update.full.size)
                        {
                            if patched.len() as u64 == update.full.size
                                && sha256_hex(&mut &patched[..])
                                    .is_ok_and(|h| h.eq_ignore_ascii_case(&update.full.sha256))
                            {
                                used_kind = DownloadKind::Delta;
                                final_bytes = Some(patched);
                            }
                        }
                    }
                }
            }
        }
    }

    let body = match final_bytes {
        Some(b) => b,
        None => {
            on_phase(Phase::Downloading);
            download_asset_bytes(
                transport,
                &update.full.url,
                update.full.size,
                "Update download failed; the installed AppImage was preserved.",
            )?
        }
    };

    let file = scratch.join(format!("shadowless-update-{}.download", std::process::id()));
    let written = (|| -> io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(&file)?;
        out.write_all(&body)?;
        out.sync_all()
    })();
    if written.is_err() {
        if !matches!(&written, Err(e) if e.kind() == io::ErrorKind::AlreadyExists) {
            let _ = std::fs::remove_file(&file);
        }
        return Err("Cannot create a temporary update download.".into());
    }
    let result = install_appimage_with(appimage, &file, &update.full.sha256, on_phase);
    let _ = std::fs::remove_file(&file);
    result.map(|()| used_kind)
}

/// Downloads and verifies a Windows full package from a manifest `AssetSpec`.
pub fn download_and_verify_windows_asset(
    transport: &dyn Transport,
    version: &str,
    asset: &manifest::AssetSpec,
    kind: WindowsPackageKind,
    destination_dir: &Path,
    on_phase: &mut dyn FnMut(Phase),
) -> Result<PathBuf, String> {
    if parse_version(version).is_none() || !manifest::trusted_asset_url(&asset.url) || !manifest::valid_sha256(&asset.sha256) {
        return Err("Invalid update selection.".into());
    }
    on_phase(Phase::Downloading);
    let body = download_asset_bytes(
        transport,
        &asset.url,
        asset.size,
        "Update download failed; your current installation was not modified.",
    )?;
    on_phase(Phase::Verifying);
    let digest = sha256_hex(&mut &body[..]).map_err(|_| "Cannot verify the downloaded update.".to_string())?;
    if !digest.eq_ignore_ascii_case(&asset.sha256) {
        return Err("Update SHA-256 verification failed; your current installation was not modified.".into());
    }
    on_phase(Phase::Installing);
    std::fs::create_dir_all(destination_dir)
        .map_err(|_| "Cannot create the update download folder.".to_string())?;
    let base = windows_asset_name(version, kind);
    let (stem, ext) = base.rsplit_once('.').unwrap_or((base.as_str(), "bin"));
    for attempt in 0..100u32 {
        let name = if attempt == 0 { base.clone() } else { format!("{stem}-{attempt}.{ext}") };
        let path = destination_dir.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut out) => {
                if out.write_all(&body).and_then(|()| out.sync_all()).is_err() {
                    let _ = std::fs::remove_file(&path);
                    return Err("Cannot write the downloaded update.".into());
                }
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("Cannot write the downloaded update.".into()),
        }
    }
    Err("Cannot write the downloaded update.".into())
}

/// In-app updates exist only in public release builds (legacy `SHADOWLESS_PUBLIC_UPDATES`); private previews are
/// downloaded from GitHub manually.
pub const fn enabled() -> bool {
    cfg!(feature = "public-updates")
}

#[cfg(test)]
mod staging_tests {
    use super::*;

    #[test]
    fn install_verifies_the_bytes_copied_into_staging() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Shadowless.AppImage");
        let download = dir.path().join("download");
        std::fs::write(&app, b"original").unwrap();
        std::fs::write(&download, b"verified").unwrap();
        let digest = sha256_hex(&mut &b"verified"[..]).unwrap();
        let result = install_appimage_with(&app, &download, &digest, &mut |phase| {
            if phase == Phase::Installing {
                std::fs::write(&download, b"modified").unwrap();
            }
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&app).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn windows_release_selection_picks_setup_or_portable_and_ignores_linux_and_prereleases() {
        let setup_digest = sha256_hex(&mut &b"setup-exe"[..]).unwrap();
        let portable_digest = sha256_hex(&mut &b"portable-zip"[..]).unwrap();
        let list = serde_json::json!([
            {
                "tag_name": "linux-v0.9.0", "draft": false, "prerelease": false,
                "assets": [{
                    "name": "Shadowless-0.9.0-Setup-win-x64.exe",
                    "browser_download_url": "https://github.com/Zefth051/Shadowless/releases/download/linux-v0.9.0/Shadowless-0.9.0-Setup-win-x64.exe",
                    "digest": format!("sha256:{setup_digest}"), "size": 9
                }]
            },
            {
                "tag_name": "v0.5.0", "draft": false, "prerelease": true,
                "assets": [{
                    "name": "Shadowless-0.5.0-Setup-win-x64.exe",
                    "browser_download_url": "https://github.com/Zefth051/Shadowless/releases/download/v0.5.0/Shadowless-0.5.0-Setup-win-x64.exe",
                    "digest": format!("sha256:{setup_digest}"), "size": 9
                }]
            },
            {
                "tag_name": "v0.4.1", "draft": false, "prerelease": false,
                "assets": [
                    {
                        "name": "Shadowless-0.4.1-Setup-win-x64.exe",
                        "browser_download_url": "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/Shadowless-0.4.1-Setup-win-x64.exe",
                        "digest": format!("sha256:{setup_digest}"), "size": 9
                    },
                    {
                        "name": "Shadowless-0.4.1-Portable-win-x64.zip",
                        "browser_download_url": "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/Shadowless-0.4.1-Portable-win-x64.zip",
                        "digest": format!("sha256:{portable_digest}"), "size": 12
                    }
                ]
            }
        ]);
        let setup = newest_windows_release(&list, "0.4.0", WindowsPackageKind::Setup).unwrap();
        assert_eq!(setup.version, "0.4.1");
        assert!(setup.url.ends_with("Shadowless-0.4.1-Setup-win-x64.exe"));
        assert!(valid_windows_selection(&setup, WindowsPackageKind::Setup));
        assert!(!valid_windows_selection(&setup, WindowsPackageKind::Portable));

        let portable = newest_windows_release(&list, "0.4.0", WindowsPackageKind::Portable).unwrap();
        assert_eq!(portable.version, "0.4.1");
        assert!(portable.url.ends_with("Shadowless-0.4.1-Portable-win-x64.zip"));
        assert!(valid_windows_selection(&portable, WindowsPackageKind::Portable));

        assert_eq!(newest_windows_release(&list, "0.4.1", WindowsPackageKind::Setup), None);
    }

    #[test]
    fn windows_download_verifies_sha256_before_writing() {
        struct StaticTransport(Vec<u8>);
        impl Transport for StaticTransport {
            fn get(&self, _: &str, _: usize, _: bool) -> Result<Response, FetchError> {
                Ok(Response { status: 200, body: self.0.clone(), next_page: false, redirect: None })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let good_bytes = b"verified-installer".to_vec();
        let release = Release {
            version: "0.4.1".into(),
            url: "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/Shadowless-0.4.1-Setup-win-x64.exe".into(),
            sha256: sha256_hex(&mut &good_bytes[..]).unwrap(),
            size: good_bytes.len() as u64,
        };
        let bad = download_and_verify_windows_with(
            &StaticTransport(b"tampered-installer".to_vec()),
            &release,
            WindowsPackageKind::Setup,
            dir.path(),
            &mut |_| {},
        );
        assert!(bad.unwrap_err().contains("SHA-256"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);

        let path = download_and_verify_windows_with(
            &StaticTransport(good_bytes.clone()),
            &release,
            WindowsPackageKind::Setup,
            dir.path(),
            &mut |_| {},
        ).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), good_bytes);
    }
}

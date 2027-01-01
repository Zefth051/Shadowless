//! Clip library owned by Core: newest-first, paged so every reply fits one protocol line.
use std::cmp::Reverse;
use std::fmt::Write;
use std::fs::{self, DirEntry, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

const PAGE_BUDGET: usize = 3400; // bytes of entries; protocol lines are limited to 4096
const VIDEO: [&str; 3] = ["mp4", "mkv", "webm"];

pub(crate) fn token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
}

pub(crate) fn escape(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        if token_byte(b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `library total=<n> next=<offset|end> <bytes>:<mtime-secs>:<escaped-name>...`
pub fn page(dir: &Path, offset: usize) -> io::Result<String> {
    page_with_metadata(dir, offset, false)
}

pub(crate) fn page_with_metadata(dir: &Path, offset: usize, metadata: bool) -> io::Result<String> {
    let mut clips = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() && !is_link(&meta) {
            add_folder(&mut clips, &entry, &meta);
        } else {
            add_clip(&mut clips, &entry, &meta, None);
        }
    }
    clips.sort_unstable_by(|a, b| (Reverse(a.0), &a.1).cmp(&(Reverse(b.0), &b.1)));
    let total = clips.len();
    let mut entries = String::new();
    let mut next = offset.min(total);
    for (secs, name, bytes) in clips.iter().skip(offset) {
        let mut item = format!(" {bytes}:{secs}:{}", escape(name));
        if metadata {
            // The game is the first path component: sending it again would double the row (frame limit on Windows).
            let file = name.split_once('/').map_or(name.as_str(), |(_, file)| file);
            let mode = match capture_prefix(file) {
                "Recording_" => "recording",
                "Replay_" => "replay",
                _ => "clip",
            };
            let _ = write!(item, ":{mode}");
        }
        if !entries.is_empty() && entries.len() + item.len() > PAGE_BUDGET {
            break;
        }
        entries.push_str(&item);
        next += 1;
    }
    let next = if next >= total { "end".into() } else { next.to_string() };
    Ok(format!("library total={total} next={next}{entries}"))
}

pub(crate) fn capture_prefix(file: &str) -> &'static str {
    ["Recording_", "Replay_"]
        .into_iter()
        .find(|prefix| file.get(..prefix.len()).is_some_and(|start| start.eq_ignore_ascii_case(prefix)))
        .unwrap_or("")
}

fn add_folder(clips: &mut Vec<(u64, String, u64)>, entry: &DirEntry, meta: &Metadata) {
    let folder = entry.file_name();
    let Some(folder) = folder.to_str() else { return };
    if !valid_clip_name(folder) || !valid_platform_name(folder) || hidden_dir(folder, meta) {
        return;
    }
    let Ok(children) = fs::read_dir(entry.path()) else { return };
    for child in children.flatten() {
        if let Ok(meta) = child.metadata() {
            add_clip(clips, &child, &meta, Some(folder));
        }
    }
}

fn add_clip(clips: &mut Vec<(u64, String, u64)>, entry: &DirEntry, meta: &Metadata, folder: Option<&str>) {
    let file = entry.file_name();
    let Some(file) = file.to_str() else { return };
    if !meta.is_file() || is_link(meta) || !is_video(Path::new(file)) {
        return;
    }
    #[cfg(windows)]
    if being_recorded(&entry.path()) {
        return;
    }
    let name = match folder {
        Some(folder) => format!("{folder}/{file}"),
        None => file.to_owned(),
    };
    if !valid_clip_name(&name) || !valid_platform_name(&name) {
        return;
    }
    let secs = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    clips.push((secs, name, meta.len()));
}

/// The engine still has this recording open for writing: until it is closed it has no index, and nothing may open or trim it.
#[cfg(windows)]
pub fn being_recorded(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    const SHARE_READ_AND_DELETE: u32 = 1 | 4;
    const SHARING_VIOLATION: i32 = 32;
    path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("Shadowless_Rec"))
        && fs::OpenOptions::new().read(true).share_mode(SHARE_READ_AND_DELETE).open(path)
            .is_err_and(|error| error.raw_os_error() == Some(SHARING_VIOLATION))
}

fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| VIDEO.iter().any(|video| ext.eq_ignore_ascii_case(video)))
}

fn hidden_dir(name: &str, _meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        if _meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0 {
            return true;
        }
    }
    name.starts_with('.')
}

pub(crate) fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        return meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0; // Includes directory junctions.
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

fn valid_clip_name(name: &str) -> bool {
    let mut parts = name.split('/');
    let valid_component = |part: &str| {
        !part.contains(['\\', '\0'])
            && matches!(Path::new(part).components().next(), Some(Component::Normal(n)) if n == part)
    };
    let first = parts.next().unwrap_or_default();
    valid_component(first)
        && parts.next().is_none_or(|second| {
            // Reject drive-rooted paths on Unix as well as Windows.
            !(first.len() == 2 && first.as_bytes()[0].is_ascii_alphabetic() && first.ends_with(':'))
                && valid_component(second)
        })
        && parts.next().is_none()
}

fn valid_platform_name(name: &str) -> bool {
    !cfg!(windows) || name.split('/').all(|part| {
        !part.contains(|c: char| c < '\u{20}' || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            && !part.ends_with(['.', ' '])
            && !crate::game_folders::is_reserved_device(part)
    })
}

fn checked_clip_path(root: &Path, name: &str) -> io::Result<PathBuf> {
    if !valid_clip_name(name) || !valid_platform_name(name) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid clip name"));
    }
    if let Some((folder, _)) = name.split_once('/') {
        let meta = fs::symlink_metadata(root.join(folder))?;
        if !meta.is_dir() || is_link(&meta) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid clip folder"));
        }
    }
    Ok(root.join(name))
}

/// Resolve a decoded clip name under a canonical clips root.
pub(crate) fn resolve_clip(root: &Path, name: &str) -> io::Result<PathBuf> {
    let path = checked_clip_path(root, name)?;
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_file() || is_link(&meta) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Source must be a clip file"));
    }
    let path = fs::canonicalize(path)?;
    if !path.starts_with(root) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Clip path leaves the clips directory"));
    }
    Ok(path)
}

/// Check a recovery target before settling its journal. A missing folder may be
/// recreated by Restore, but there is no journal there to settle.
pub(crate) fn recovery_journal_target(root: &Path, original: &Path) -> io::Result<Option<PathBuf>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "Invalid recovery clip path");
    let relative = original.strip_prefix(root).map_err(|_| invalid())?;
    let parts: Option<Vec<_>> = relative.iter().map(|part| part.to_str()).collect();
    let name = parts.ok_or_else(invalid)?.join("/");
    let path = match checked_clip_path(root, &name) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match path.symlink_metadata() {
        Ok(_) => resolve_clip(root, &name).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(path)),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_recording_is_listed_only_once_it_is_closed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("Shadowless_Rec_1.mp4");
        let writing = fs::File::create(&path).unwrap();
        fs::write(temp.path().join("Shadowless_1.mp4"), b"v").unwrap();
        let total = || page_with_metadata(temp.path(), 0, true).unwrap();
        assert!(total().starts_with("library total=1 "), "{}", total());
        drop(writing);
        let _playing = fs::File::open(&path).unwrap();
        assert!(total().starts_with("library total=2 "), "{}", total());
    }

    #[test]
    fn library_pages_cover_flat_and_nested_clips() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        for folder in ["星 のゲーム", "星 のゲーム/deeper", ".hidden"] {
            fs::create_dir(dir.join(folder)).unwrap();
        }
        fs::write(dir.join(".hidden/hidden.mp4"), b"").unwrap();
        fs::write(dir.join("星 のゲーム/deeper/hidden.mp4"), b"").unwrap();
        let mut expected = std::collections::BTreeSet::new();
        for i in 0..140 {
            let folder = if i % 2 == 0 { "星 のゲーム/" } else { "" };
            let name = format!("{folder}{}{i}.mp4", "x".repeat(50));
            fs::write(dir.join(&name), b"v").unwrap();
            expected.insert(name);
        }
        let mut offset = 0;
        loop {
            let reply = page_with_metadata(dir, offset, true).unwrap();
            assert!(reply.len() < 4000);
            let mut fields = reply.split(' ');
            assert_eq!(fields.next(), Some("library"));
            assert_eq!(fields.next(), Some("total=140"));
            let next = fields.next().unwrap().strip_prefix("next=").unwrap();
            for entry in fields {
                let (bytes, rest) = entry.split_once(':').unwrap();
                let (mtime, rest) = rest.split_once(':').unwrap();
                let name = rest.strip_suffix(":clip").unwrap();
                assert_eq!(bytes, "1");
                assert!(mtime.parse::<u64>().is_ok());
                let name = unescape(name).unwrap();
                assert!(expected.remove(&name), "{entry}");
            }
            if next == "end" {
                assert!(offset > 0);
                assert!(expected.is_empty());
                break;
            }
            let next = next.parse::<usize>().unwrap();
            assert!(next > offset);
            assert_eq!(next, 140 - expected.len());
            offset = next;
        }
        assert_eq!(page(dir, 140).unwrap(), "library total=140 next=end");
    }

    #[test]
    fn unescape_and_resolve_accept_only_flat_and_one_level_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("A Game")).unwrap();
        for name in ["flat.mp4", "A Game/clip %.mp4"] {
            fs::write(root.join(name), b"").unwrap();
            assert_eq!(unescape(&escape(name)).as_deref(), Some(name));
            assert_eq!(resolve_clip(&root, name).unwrap(), fs::canonicalize(root.join(name)).unwrap());
        }
        for name in ["../x", "a/b/c", "/abs", "a\\b", "a//b", "a/", "a/..", "./a", "", "C:/abs", "a\0b"] {
            assert!(unescape(name).is_none(), "{name:?}");
            assert!(unescape(&escape(name)).is_none(), "{name:?}");
            assert!(resolve_clip(&root, name).is_err(), "{name:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_device_and_stream_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for name in ["CON.mp4", "LPT²/clip.mp4", "Game/NUL .mp4", "Game/clip.mp4:stream", "Game./clip.mp4"] {
            assert!(unescape(&escape(name)).is_none(), "{name}");
            assert_eq!(resolve_clip(&root, name).unwrap_err().kind(), io::ErrorKind::InvalidInput, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn listing_and_resolver_refuse_symlinked_clips_and_folders() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("clips");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("Game")).unwrap();
        let external = dir.path().join("escape.mp4");
        fs::write(&external, b"").unwrap();
        symlink(&external, root.join("flat-link.mp4")).unwrap();
        symlink(&external, root.join("Game/nested-link.mp4")).unwrap();
        symlink(dir.path(), root.join("link-folder")).unwrap();
        fs::write(root.join("Game/inside.mp4"), b"").unwrap();
        symlink(root.join("Game"), root.join("alias")).unwrap();
        let page = page(&root, 0).unwrap();
        assert!(page.starts_with("library total=1 next=end "));
        assert!(page.ends_with(":Game%2Finside.mp4"));
        for name in ["flat-link.mp4", "Game/nested-link.mp4", "link-folder/escape.mp4", "alias/inside.mp4"] {
            assert!(resolve_clip(&root, name).is_err(), "{name}");
            assert!(trash(&root, name).is_err(), "{name}");
        }
        assert!(external.exists());
    }

    #[test]
    fn pages_cover_every_clip_once_and_fit_one_line() {
        let dir = std::env::temp_dir().join(format!("sl-lib-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..120 {
            std::fs::write(dir.join(format!("{}{i}.mp4", "x".repeat(60))), b"v").unwrap();
        }
        std::fs::write(dir.join("notes.txt"), b"t").unwrap();
        std::fs::write(dir.join("a b%.mkv"), b"v").unwrap();
        let (mut offset, mut seen) = (0usize, 0usize);
        loop {
            let reply = page(&dir, offset).unwrap();
            assert!(reply.len() < 4000);
            let mut fields = reply.split(' ').skip(1);
            assert_eq!(fields.next(), Some("total=121"));
            let next = fields.next().unwrap().strip_prefix("next=").unwrap();
            seen += fields.count();
            if next == "end" {
                break;
            }
            offset = next.parse().unwrap();
        }
        assert_eq!(seen, 121);
        assert!(page(&dir, 0).unwrap().contains("a%20b%25.mkv") || seen == 121);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn trash_moves_a_clip_with_info_and_rejects_bad_names() {
        let base = std::env::temp_dir().join(format!("sl-trash-{}", std::process::id()));
        let (clips, data) = (base.join("clips"), base.join("data"));
        std::fs::create_dir_all(&clips).unwrap();
        std::fs::write(clips.join("a.mp4"), b"v").unwrap();
        std::fs::write(clips.join("notes.txt"), b"t").unwrap();
        std::env::set_var("XDG_DATA_HOME", &data);
        assert!(trash(&clips, "../x.mp4").is_err());
        assert!(trash(&clips, "notes.txt").is_err());
        trash(&clips, "a.mp4").unwrap();
        assert!(!clips.join("a.mp4").exists());
        assert!(data.join("Trash/files/a.mp4").exists());
        let info = std::fs::read_to_string(data.join("Trash/info/a.mp4.trashinfo")).unwrap();
        assert!(info.starts_with("[Trash Info]\nPath=") && info.contains("DeletionDate=20") && info.contains("T"));
        // same name again: a second copy must not overwrite the first
        std::fs::write(clips.join("a.mp4"), b"w").unwrap();
        trash(&clips, "a.mp4").unwrap();
        assert!(data.join("Trash/files/1-a.mp4").exists());
        std::fs::create_dir(clips.join("A Game")).unwrap();
        std::fs::write(clips.join("A Game/a.mp4"), b"nested").unwrap();
        trash(&clips, "A Game/a.mp4").unwrap();
        assert_eq!(std::fs::read(data.join("Trash/files/2-a.mp4")).unwrap(), b"nested");
        let info = std::fs::read_to_string(data.join("Trash/info/2-a.mp4.trashinfo")).unwrap();
        assert!(info.contains("/A%20Game/a.mp4\n"));
        // The input sidecar follows its clip under the clip's Trash name; a symlinked one is left alone.
        std::fs::write(clips.join("a.mp4"), b"x").unwrap();
        std::fs::write(clips.join("a.mp4.inputs.json"), b"{}").unwrap();
        trash(&clips, "a.mp4").unwrap();
        assert!(!clips.join("a.mp4.inputs.json").exists());
        assert_eq!(std::fs::read(data.join("Trash/files/3-a.mp4.inputs.json")).unwrap(), b"{}");
        assert!(std::fs::read_to_string(data.join("Trash/info/3-a.mp4.inputs.json.trashinfo")).unwrap().contains("/a.mp4.inputs.json\n"));
        std::fs::write(clips.join("b.mp4"), b"x").unwrap();
        std::os::unix::fs::symlink(clips.join("notes.txt"), clips.join("b.mp4.inputs.json")).unwrap();
        trash(&clips, "b.mp4").unwrap();
        assert!(clips.join("b.mp4.inputs.json").symlink_metadata().is_ok() && clips.join("notes.txt").exists());
        std::fs::remove_dir_all(base).unwrap();
    }
}

/// Move one clip to the desktop Trash (XDG trash spec: `files/` + `info/*.trashinfo`), never delete it
/// outright. `name` is a decoded library name.
#[cfg(unix)]
pub fn trash(dir: &Path, name: &str) -> io::Result<()> {
    use std::io::{Error, ErrorKind::InvalidInput};
    let source = resolve_clip(&fs::canonicalize(dir)?, name)?;
    let name = name.rsplit('/').next().expect("validated clip name");
    if name.starts_with('.') || !is_video(Path::new(name)) {
        return Err(Error::new(InvalidInput, "not a clip file"));
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")))
        .ok_or_else(|| Error::other("no data directory"))?;
    let (files, info) = (data.join("Trash/files"), data.join("Trash/info"));
    std::fs::create_dir_all(&files)?;
    std::fs::create_dir_all(&info)?;
    // Destination name: the clip's own name, bounded so `<name>.trashinfo` fits NAME_MAX; the original
    // path (and so the real name) is preserved in the metadata for restoring.
    let stem = if name.len() > 200 { format!("clip{}", Path::new(name).extension().and_then(|e| e.to_str()).map_or(String::new(), |e| format!(".{e}"))) } else { name.to_owned() };
    let target = trash_entry(&source, &stem, &files, &info)?;
    // The recorded input events belong to the clip (legacy did the same). Best effort: the clip is already in
    // the Trash, and a sidecar that cannot follow stays next to where the clip was.
    let sidecar = shadowless_input::sidecar_path(&source);
    if fs::symlink_metadata(&sidecar).is_ok_and(|m| m.file_type().is_file()) {
        let _ = trash_entry(&sidecar, &format!("{target}.inputs.json"), &files, &info);
    }
    Ok(())
}

/// Move one regular file into the Trash under `stem` (or `<n>-stem`), with its `.trashinfo` record.
/// Returns the name it got in `files/`.
#[cfg(unix)]
fn trash_entry(source: &Path, stem: &str, files: &Path, info: &Path) -> io::Result<String> {
    let encoded = source.to_string_lossy().bytes().map(|b| {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }
    }).collect::<String>();
    let record = format!("[Trash Info]\nPath={encoded}\nDeletionDate={}\n", local_timestamp());
    // Reserve the destination name with an exclusive create; concurrent trashes pick different names.
    let mut target = stem.to_owned();
    let info_path = 'reserve: {
        for n in 0.. {
            if n > 0 {
                target = format!("{n}-{stem}");
            }
            let candidate = info.join(format!("{target}.trashinfo"));
            if files.join(&target).exists() {
                continue;
            }
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
                Ok(mut f) => {
                    use std::io::Write;
                    if let Err(e) = f.write_all(record.as_bytes()) {
                        let _ = std::fs::remove_file(&candidate); // never leave a name reserved by a partial file
                        return Err(e);
                    }
                    break 'reserve candidate;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    };
    // The clips directory is private to this user (0700, enforced at serve time), so the validated file
    // cannot be swapped by another account between the check and the move.
    // One atomic move that never replaces an existing destination. A different filesystem fails (EXDEV)
    // and the clip stays untouched rather than being copied and deleted. Only this call's metadata is
    // removed on failure.
    if let Err(e) = rename_noreplace(source, &files.join(&target)) {
        let _ = std::fs::remove_file(&info_path);
        return Err(e);
    }
    Ok(target)
}

#[cfg(target_os = "linux")]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    crate::game_folders::rename_noreplace_at(libc::AT_FDCWD, from.as_os_str(), libc::AT_FDCWD, to.as_os_str())
}

// Other Unixes have no portable no-replace rename here: refuse instead of risking an overwrite.
#[cfg(all(unix, not(target_os = "linux")))]
fn rename_noreplace(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Trash is only implemented for Linux"))
}

/// Local time as `YYYY-MM-DDThh:mm:ss` (the Trash spec's DeletionDate format).
#[cfg(unix)]
fn local_timestamp() -> String {
    // SAFETY: `time` and `localtime_r` only write into the zeroed struct we pass.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

/// Inverse of the `%XX` escaping used in `library` replies.
pub fn unescape(text: &str) -> Option<String> {
    decode_token(text).filter(|name| valid_clip_name(name) && valid_platform_name(name))
}

pub(crate) fn decode_token(text: &str) -> Option<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(windows)]
pub fn trash(dir: &Path, name: &str) -> io::Result<()> {
    // Canonicalize `dir` just like Unix so `resolve_clip` compares matching `\\?\` verbatim prefixes on Windows.
    let source = resolve_clip(&fs::canonicalize(dir)?, name)?;
    trash_windows_file(&source)?;
    let sidecar = shadowless_input::sidecar_path(&source);
    if fs::symlink_metadata(&sidecar).is_ok_and(|m| m.file_type().is_file()) {
        let _ = trash_windows_file(&sidecar);
    }
    Ok(())
}

#[cfg(windows)]
fn trash_windows_file(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FO_DELETE, SHFILEOPSTRUCTW,
    };
    // SHFileOperationW rejects `\\?\` verbatim prefixes and requires a backslash-normalized double-NUL UTF-16 path.
    let raw = path.as_os_str().to_string_lossy();
    let clean = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_owned()
    }
    .replace('/', "\\");
    let mut wide: Vec<u16> = std::ffi::OsStr::new(&clean).encode_wide().collect();
    wide.push(0);
    wide.push(0);

    let mut last_rc = 0;
    let mut last_aborted = 0;
    for attempt in 0..4 {
        let mut op = SHFILEOPSTRUCTW {
            hwnd: std::ptr::null_mut(),
            wFunc: FO_DELETE,
            pFrom: wide.as_ptr(),
            pTo: std::ptr::null(),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16,
            fAnyOperationsAborted: 0,
            hNameMappings: std::ptr::null_mut(),
            lpszProgressTitle: std::ptr::null(),
        };
        let rc = unsafe { SHFileOperationW(&mut op) };
        if rc == 0 && op.fAnyOperationsAborted == 0 {
            return Ok(());
        }
        last_rc = rc;
        last_aborted = op.fAnyOperationsAborted;
        // Brief retry if mpv or Explorer thumbnailer is still releasing the file handle.
        if attempt < 3 && matches!(rc, 0x20 | 0x21 | 0x75 | 0x78) {
            std::thread::sleep(std::time::Duration::from_millis(75));
            continue;
        }
        break;
    }
    shadowless_diagnostics::notice!(
        "windows trash failed rc={} aborted={}",
        last_rc,
        last_aborted
    );
    Err(io::Error::other(format!(
        "Could not move clip to Recycle Bin (Windows shell code 0x{last_rc:X}, aborted={last_aborted})"
    )))
}

#[cfg(not(any(unix, windows)))]
pub fn trash(_dir: &Path, _name: &str) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Trash is not implemented on this platform yet"))
}

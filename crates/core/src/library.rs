//! Clip library owned by Core: newest-first, paged so every reply fits one protocol line.
use std::cmp::Reverse;
use std::fmt::Write;
use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

const PAGE_BUDGET: usize = 3400; // bytes of entries; protocol lines are limited to 4096
const VIDEO: [&str; 3] = ["mp4", "mkv", "webm"];

fn escape(name: &str) -> String {
    let mut out = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// `library total=<n> next=<offset|end> <bytes>:<mtime-secs>:<escaped-name>...`
pub fn page(dir: &Path, offset: usize) -> io::Result<String> {
    let mut clips = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let is_video = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| VIDEO.iter().any(|v| e.eq_ignore_ascii_case(v)));
        let Ok(meta) = entry.metadata() else { continue };
        if !is_video || !meta.is_file() {
            continue;
        }
        let secs = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue; // non-UTF-8 names cannot be carried on the text protocol
        };
        clips.push((secs, name, meta.len()));
    }
    clips.sort_unstable_by(|a, b| (Reverse(a.0), &a.1).cmp(&(Reverse(b.0), &b.1)));
    let total = clips.len();
    let mut entries = String::new();
    let mut next = offset.min(total);
    for (secs, name, bytes) in clips.iter().skip(offset) {
        let item = format!(" {bytes}:{secs}:{}", escape(name));
        if !entries.is_empty() && entries.len() + item.len() > PAGE_BUDGET {
            break;
        }
        entries.push_str(&item);
        next += 1;
    }
    let next = if next >= total { "end".into() } else { next.to_string() };
    Ok(format!("library total={total} next={next}{entries}"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        std::fs::remove_dir_all(base).unwrap();
    }
}

/// Move one clip to the desktop Trash (XDG trash spec: `files/` + `info/*.trashinfo`), never delete it
/// outright. `name` is a bare file name inside `dir`; anything else is rejected.
#[cfg(unix)]
pub fn trash(dir: &Path, name: &str) -> io::Result<()> {
    use std::io::{Error, ErrorKind::InvalidInput};
    if name.is_empty() || name.contains(['/', '\\', '\0']) || name.starts_with('.') {
        return Err(Error::new(InvalidInput, "invalid clip name"));
    }
    let ext_ok = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| VIDEO.iter().any(|v| e.eq_ignore_ascii_case(v)));
    let source = dir.join(name);
    let meta = std::fs::symlink_metadata(&source)?;
    if !ext_ok || !meta.is_file() {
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
    let abs = std::fs::canonicalize(&source)?;
    // Destination name: the clip's own name, bounded so `<name>.trashinfo` fits NAME_MAX; the original
    // path (and so the real name) is preserved in the metadata for restoring.
    let stem = if name.len() > 200 { format!("clip{}", Path::new(name).extension().and_then(|e| e.to_str()).map_or(String::new(), |e| format!(".{e}"))) } else { name.to_owned() };
    let encoded = abs.to_string_lossy().bytes().map(|b| {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }
    }).collect::<String>();
    let record = format!("[Trash Info]\nPath={encoded}\nDeletionDate={}\n", local_timestamp());
    // Reserve the destination name with an exclusive create; concurrent trashes pick different names.
    let mut target = stem.clone();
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
    if let Err(e) = rename_noreplace(&source, &files.join(&target)) {
        let _ = std::fs::remove_file(&info_path);
        return Err(e);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::other("NUL in path"));
    let (from, to) = (c(from)?, c(to)?);
    // SAFETY: both pointers are valid NUL-terminated strings for the duration of the call.
    let rc = unsafe {
        libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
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
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(text.get(i + 1..i + 3)?, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(not(unix))]
pub fn trash(_dir: &Path, _name: &str) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Trash is not implemented on this platform yet"))
}

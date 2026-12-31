//! File completed clips in a single directory named for the game.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{self, Path, PathBuf};

/// Turn a game title into a visible filename component on Windows and Unix.
pub fn folder_name(game: &str) -> Option<String> {
    let clean: String = game
        .chars()
        .filter(|&c| {
            !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let clean = clean.trim_start_matches(|c: char| c == '.' || c.is_whitespace());
    let mut name: String = clean.chars().take(64).collect();
    // A filesystem may also cap the component at 255 UTF-8 bytes.
    while name.len() > 255 {
        name.pop();
    }
    let name = name.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    if name.is_empty() || is_reserved_device(name) {
        return None;
    }
    Some(name.to_owned())
}

pub(crate) fn is_reserved_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let device_port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || matches!(
        device_port,
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

/// File a new clip without replacing another clip or changing a path with recovery history.
pub fn file_into_game_folder(
    clips: &Path,
    saved: &Path,
    game: &str,
    has_history: impl Fn(&Path) -> bool,
) -> io::Result<PathBuf> {
    let invalid = |reason| io::Error::new(io::ErrorKind::InvalidInput, reason);
    let folder = folder_name(game).ok_or_else(|| invalid("Invalid game folder name"))?;
    let source = saved
        .file_name()
        .ok_or_else(|| invalid("Missing clip filename"))?;
    if cfg!(windows) && (source.to_string_lossy().contains(':') || is_reserved_device(&source.to_string_lossy())) {
        return Err(invalid("Invalid clip filename"));
    }
    let parent = saved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let root_meta = fs::symlink_metadata(clips)?;
    if !root_meta.is_dir() || crate::library::is_link(&root_meta) {
        return Err(invalid("Clips root must be a directory"));
    }
    let root = fs::canonicalize(clips)?;
    let parent = path::absolute(parent)?;
    if parent != path::absolute(clips)? && parent != root {
        return Err(invalid(
            "Saved clip must be a direct child of the clips directory",
        ));
    }
    let meta = fs::symlink_metadata(root.join(source))?;
    if !meta.is_file() || crate::library::is_link(&meta) {
        return Err(invalid("Saved clip must be a regular file"));
    }
    if has_history(&fs::canonicalize(root.join(source))?) {
        return Ok(saved.to_owned());
    }

    let sidecar = shadowless_media::marker_sidecar_path(Path::new(source));
    let has_markers = match fs::symlink_metadata(root.join(&sidecar)) {
        Ok(meta) if meta.is_file() && !crate::library::is_link(&meta) => true,
        Ok(_) => return Err(invalid("Marker sidecar must be a regular file")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    let target = open_folder(&root, &folder)?;
    let destination = root.join(&folder);
    for index in 0.. {
        let filename = if index == 0 {
            source.to_os_string()
        } else if sidecar.as_os_str().len() + 21 <= 255 {
            let original = Path::new(source);
            let mut name = original.file_stem().unwrap_or(source).to_os_string();
            name.push(format!("-{index}"));
            if let Some(ext) = original.extension() {
                name.push(".");
                name.push(ext);
            }
            name
        } else {
            // Leave space for the suffix even when the original used the full name limit.
            let prefix = crate::library::capture_prefix(&source.to_string_lossy());
            let mut name = PathBuf::from(format!("{prefix}clip-{index}"));
            if let Some(ext) = Path::new(source).extension().filter(|ext| ext.len() <= 32) {
                name.set_extension(ext);
            }
            name.into_os_string()
        };
        let marker_target = shadowless_media::marker_sidecar_path(Path::new(&filename));
        let occupied = |n: &Path| destination.join(n).symlink_metadata().is_ok();
        // A journal or historical version can still exist after its clip disappears.
        if occupied(Path::new(&filename)) || occupied(&marker_target) || has_history(&destination.join(&filename)) {
            continue;
        }
        if has_markers {
            match target.move_file(sidecar.as_os_str(), marker_target.as_os_str()) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        match target.move_file(source, &filename) {
            Ok(()) => return Ok(clips.join(&folder).join(filename)),
            Err(error) => {
                if has_markers {
                    target.move_back(marker_target.as_os_str(), sidecar.as_os_str())?;
                }
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
        }
    }
    unreachable!()
}

/// Manually recategorize an existing clip (from root or another game folder) into `<clips>/<game>/`
/// or back to `<clips>/` root when `game` is empty or `"Desktop"`. Moves markers and input events alongside.
/// Returns the new clip relative name (e.g. `"Roblox/Clip.mp4"` or `"Clip.mp4"`).
pub fn recategorize_clip(clips: &Path, clip_rel: &str, game: &str) -> io::Result<String> {
    recategorize_with(clips, clip_rel, game, |_, _| Ok(()))
}

fn recategorize_with(
    clips: &Path,
    clip_rel: &str,
    game: &str,
    mut before_move: impl FnMut(usize, &Path) -> io::Result<()>,
) -> io::Result<String> {
    let invalid = |reason| io::Error::new(io::ErrorKind::InvalidInput, reason);
    let meta = fs::symlink_metadata(clips)?;
    if !meta.is_dir() || crate::library::is_link(&meta) {
        return Err(invalid("Clips root must be a directory"));
    }
    let root = fs::canonicalize(clips)?;
    let source_path = crate::library::resolve_clip(&root, clip_rel)
        .map_err(|_| invalid("Clip not found or invalid clip name"))?;
    let source_name = source_path
        .file_name()
        .ok_or_else(|| invalid("Missing clip filename"))?
        .to_os_string();

    let trimmed = game.trim();
    let target_folder = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("desktop") {
        None
    } else {
        Some(folder_name(trimmed).ok_or_else(|| invalid("Invalid game folder name"))?)
    };

    let mut target = match &target_folder {
        Some(folder) => open_folder(&root, folder)?,
        None => root_folder(&root)?,
    };
    let dest_dir = target_folder.as_ref().map_or_else(|| root.clone(), |folder| root.join(folder));

    // No-op if already in the requested folder.
    if source_path.parent().and_then(|p| fs::canonicalize(p).ok()).as_deref() == Some(dest_dir.as_path()) {
        return Ok(clip_rel.to_owned());
    }

    target.set_source(source_path.parent().ok_or_else(|| invalid("Missing source folder"))?, &root)?;
    let companions = |path: &Path| [
        shadowless_media::marker_sidecar_path(path),
        shadowless_input::sidecar_path(path),
    ];
    let mut sources = Vec::new();
    for path in companions(&source_path) {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && !crate::library::is_link(&meta) => sources.push(path),
            Ok(_) => return Err(invalid("Clip companion must be a regular file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(error),
        }
    }
    // Publish the video last. On failure, move the already-transferred companions back without overwriting.
    sources.push(source_path.clone());

    for index in 0u32..1000 {
        let candidate_name = if index == 0 {
            source_name.clone()
        } else {
            let orig = Path::new(&source_name);
            let mut n = orig.file_stem().unwrap_or(&source_name).to_os_string();
            n.push(format!("-{index}"));
            if let Some(ext) = orig.extension() {
                n.push(".");
                n.push(ext);
            }
            n
        };
        let dest_path = dest_dir.join(&candidate_name);
        if std::iter::once(dest_path.clone()).chain(companions(&dest_path)).any(|path| path.symlink_metadata().is_ok()) {
            continue;
        }
        let destinations = [companions(&dest_path).to_vec(), vec![dest_path.clone()]].concat();
        let mut moved: Vec<(&Path, &Path)> = Vec::new();
        let result: io::Result<()> = (|| {
            for (index, source) in sources.iter().enumerate() {
                let destination = if source == &source_path { &dest_path } else if source == &companions(&source_path)[0] {
                    &destinations[0]
                } else { &destinations[1] };
                before_move(index, destination)?;
                target.move_file(source.file_name().unwrap(), destination.file_name().unwrap())?;
                moved.push((source, destination));
            }
            Ok(())
        })();
        if let Err(error) = result {
            for (source, destination) in moved.into_iter().rev() {
                target.move_back(destination.file_name().unwrap(), source.file_name().unwrap())
                    .map_err(|rollback| io::Error::other(format!("Clip move failed: {error}; rollback failed: {rollback}")))?;
            }
            if error.kind() == io::ErrorKind::AlreadyExists { continue; }
            return Err(error);
        }
        let rel = match target_folder {
            Some(folder) => format!("{folder}/{}", candidate_name.to_string_lossy()),
            None => candidate_name.to_string_lossy().into_owned(),
        };
        return Ok(rel);
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "Too many clip filename collisions"))
}

#[cfg(target_os = "linux")]
struct GameFolder {
    root: fs::File,
    target: fs::File,
}

#[cfg(target_os = "linux")]
fn open_folder(root: &Path, name: &str) -> io::Result<GameFolder> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;

    let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let root = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(root)?;
    let name = std::ffi::CString::new(name).map_err(io::Error::other)?;
    // Use the open clips directory for both operations so its path cannot be redirected.
    // SAFETY: root is open and name is NUL-terminated.
    if unsafe { libc::mkdirat(root.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    // SAFETY: root is open and name is NUL-terminated. A successful open returns a new fd.
    let fd = unsafe { libc::openat(root.as_raw_fd(), name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd has just been opened and has no other owner.
    let target = unsafe { fs::File::from_raw_fd(fd) };
    Ok(GameFolder { root, target })
}

#[cfg(target_os = "linux")]
impl GameFolder {
    fn set_source(&mut self, source: &Path, root: &Path) -> io::Result<()> {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        let relative = source.strip_prefix(root).map_err(io::Error::other)?;
        let relative = if relative.as_os_str().is_empty() { Path::new(".") } else { relative };
        let name = std::ffi::CString::new(relative.as_os_str().as_bytes()).map_err(io::Error::other)?;
        // SAFETY: resolve the validated single game-folder component against the pinned clips root.
        let fd = unsafe { libc::openat(self.root.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        self.root = unsafe { fs::File::from_raw_fd(fd) };
        Ok(())
    }

    fn move_file(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        rename_noreplace_at(self.root.as_raw_fd(), from, self.target.as_raw_fd(), to)
    }

    fn move_back(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        rename_noreplace_at(self.target.as_raw_fd(), from, self.root.as_raw_fd(), to)
    }
}

#[cfg(target_os = "linux")]
fn root_folder(root: &Path) -> io::Result<GameFolder> {
    use std::os::unix::fs::OpenOptionsExt;
    let root = fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(root)?;
    Ok(GameFolder { target: root.try_clone()?, root })
}

#[cfg(target_os = "linux")]
pub(crate) fn rename_noreplace_at(
    from_dir: std::os::fd::RawFd,
    from: &OsStr,
    to_dir: std::os::fd::RawFd,
    to: &OsStr,
) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let from = std::ffi::CString::new(from.as_bytes()).map_err(io::Error::other)?;
    let to = std::ffi::CString::new(to.as_bytes()).map_err(io::Error::other)?;
    // SAFETY: both pointers are valid NUL-terminated strings for the duration of the call.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from_dir,
            from.as_ptr(),
            to_dir,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
struct GameFolder {
    root: PathBuf,
    target: PathBuf,
    #[cfg(windows)]
    _guards: Vec<fs::File>,
}

#[cfg(not(target_os = "linux"))]
fn open_folder(root: &Path, name: &str) -> io::Result<GameFolder> {
    let mut folder = root_folder(root)?;
    let target = root.join(name);
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&target)
    };
    #[cfg(not(unix))]
    let created = fs::create_dir(&target);
    match created {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = fs::symlink_metadata(&target)?;
    if !meta.is_dir() || crate::library::is_link(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid game folder",
        ));
    }
    let target = fs::canonicalize(target)?;
    if target.parent() != Some(root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Game folder leaves the clips directory",
        ));
    }
    #[cfg(windows)]
    folder._guards.extend(pin_directories(&target)?);
    folder.target = target;
    Ok(folder)
}

#[cfg(not(target_os = "linux"))]
fn root_folder(root: &Path) -> io::Result<GameFolder> {
    Ok(GameFolder {
        root: root.to_owned(), target: root.to_owned(),
        #[cfg(windows)] _guards: pin_directories(root)?,
    })
}

#[cfg(windows)]
fn pin_directories(path: &Path) -> io::Result<Vec<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};
    let mut guards = Vec::new();
    // Pin ancestors first: no directory can be exchanged for a junction after it was checked.
    for directory in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let file = fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(directory)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || crate::library::is_link(&meta) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Clip directory must not be a link or reparse point"));
        }
        guards.push(file);
    }
    Ok(guards)
}

#[cfg(not(target_os = "linux"))]
impl GameFolder {
    fn set_source(&mut self, source: &Path, _root: &Path) -> io::Result<()> {
        #[cfg(windows)] self._guards.extend(pin_directories(source)?);
        self.root = source.to_owned();
        Ok(())
    }

    fn move_file(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let from = self.root.join(from);
        let to = self.target.join(to);
        move_noreplace(&from, &to)
    }

    fn move_back(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        move_noreplace(&self.target.join(from), &self.root.join(to))
    }
}

#[cfg(windows)]
fn move_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>()
    };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: the canonical paths are NUL-terminated. Zero flags prevent replacement or copying.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn move_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    if let Err(error) = fs::remove_file(from) {
        let _ = fs::remove_file(to);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_game_folder_names() {
        assert_eq!(
            folder_name("../..\\Arcade\n:<>?*|\"."),
            Some("Arcade".into())
        );
        assert_eq!(
            folder_name("  星のカービィ – Édition  "),
            Some("星のカービィ – Édition".into())
        );
        assert_eq!(folder_name(&"界".repeat(65)), Some("界".repeat(64)));
        assert!(folder_name(&"🎮".repeat(65)).unwrap().len() <= 255);
        for invalid in [
            "",
            ".",
            "..",
            "/\\\t",
            "CON",
            "aux.txt",
            "nUl ",
            "COM¹.games",
            "LPT9",
            "CONIN$",
        ] {
            assert_eq!(folder_name(invalid), None, "{invalid}");
        }
        assert_eq!(folder_name("COM10"), Some("COM10".into()));
    }

    #[test]
    fn files_clips_without_overwriting_and_refuses_non_children() {
        let tmp = tempfile::tempdir().unwrap();
        let clips = tmp.path().join("clips");
        fs::create_dir(&clips).unwrap();
        let source = clips.join("clip.mp4");
        let first = clips.join("Arcade/clip.mp4");
        fs::write(&source, b"first").unwrap();
        assert_eq!(
            file_into_game_folder(&clips, &source, "Arcade", |_| false).unwrap(),
            first
        );
        assert!(!source.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                first
                    .parent()
                    .unwrap()
                    .metadata()
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        fs::write(&source, b"second").unwrap();
        let markers = [shadowless_media::Marker { t: 2.0, label: "boss".into() }];
        shadowless_media::write_markers(&source, &markers).unwrap();
        let second = file_into_game_folder(&clips, &source, "Arcade", |_| false).unwrap();
        assert_ne!(second, first);
        assert_eq!(fs::read(&first).unwrap(), b"first");
        assert_eq!(fs::read(&second).unwrap(), b"second");
        assert_eq!(shadowless_media::read_markers(&second), markers);
        assert!(!shadowless_media::marker_sidecar_path(&source).exists());
        assert!(!shadowless_media::marker_sidecar_path(&first).exists());
        let outside = tmp.path().join("outside.mp4");
        fs::write(&outside, b"outside").unwrap();
        for wrong in [&first, &outside] {
            assert!(file_into_game_folder(&clips, wrong, "Another Game", |_| false).is_err());
            assert!(wrong.exists());
        }
        assert!(!clips.join("Another Game").exists());
    }

    #[test]
    fn filing_avoids_orphan_journals_and_paths_reserved_by_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let game = root.join("Arcade");
        fs::create_dir(&game).unwrap();
        let source = root.join("Replay_same.mp4");
        let orphan = shadowless_media::marker_sidecar_path(&game.join("Replay_same.mp4"));
        fs::write(&orphan, b"journal").unwrap();
        fs::write(&source, b"fresh clip").unwrap();
        let historical = game.join("Replay_same-1.mp4");

        let moved = file_into_game_folder(&root, &source, "Arcade", |candidate| candidate == historical).unwrap();
        assert_eq!(moved, game.join("Replay_same-2.mp4"));
        assert!(!historical.exists());
        assert_eq!(fs::read(orphan).unwrap(), b"journal");
        assert_eq!(fs::read(moved).unwrap(), b"fresh clip");
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_source_and_folder_and_preserves_collision_links() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let clips = tmp.path().join("clips");
        fs::create_dir(&clips).unwrap();
        let outside = tmp.path().join("outside.mp4");
        fs::write(&outside, b"outside").unwrap();
        let source = clips.join("clip.mp4");
        symlink(&outside, &source).unwrap();
        assert!(file_into_game_folder(&clips, &source, "Arcade", |_| false).is_err());
        assert!(!clips.join("Arcade").exists());
        fs::remove_file(&source).unwrap();
        fs::write(&source, b"clip").unwrap();
        symlink(tmp.path(), clips.join("Arcade")).unwrap();
        assert!(file_into_game_folder(&clips, &source, "Arcade", |_| false).is_err());
        assert!(!tmp.path().join("clip.mp4").exists());
        assert!(source.exists());

        let folder = clips.join("Other");
        fs::create_dir(&folder).unwrap();
        let occupied = folder.join("clip.mp4");
        symlink(&outside, &occupied).unwrap();
        let moved = file_into_game_folder(&clips, &source, "Other", |_| false).unwrap();
        assert_ne!(moved, occupied);
        assert!(occupied.is_symlink());
        assert_eq!(fs::read(outside).unwrap(), b"outside");
    }

    #[test]
    fn recategorize_clip_moves_between_game_folders_and_root_with_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let clips = tmp.path().join("clips");
        fs::create_dir(&clips).unwrap();
        let clip = clips.join("Replay_1.mp4");
        let sidecar = shadowless_media::marker_sidecar_path(&clip);
        fs::write(&clip, b"video").unwrap();
        fs::write(&sidecar, b"[]").unwrap();
        fs::write(shadowless_input::sidecar_path(&clip), b"input events").unwrap();

        let moved1 = recategorize_clip(&clips, "Replay_1.mp4", "Roblox").unwrap();
        assert_eq!(moved1, "Roblox/Replay_1.mp4");
        assert!(clips.join("Roblox/Replay_1.mp4").is_file());
        assert!(shadowless_media::marker_sidecar_path(&clips.join("Roblox/Replay_1.mp4")).is_file());
        assert_eq!(fs::read(shadowless_input::sidecar_path(&clips.join(&moved1))).unwrap(), b"input events");
        assert!(!shadowless_input::sidecar_path(&clip).exists());

        let moved2 = recategorize_clip(&clips, &moved1, "Counter-Strike 2").unwrap();
        assert_eq!(moved2, "Counter-Strike 2/Replay_1.mp4");
        assert!(clips.join("Counter-Strike 2/Replay_1.mp4").is_file());
        assert_eq!(fs::read(shadowless_input::sidecar_path(&clips.join(&moved2))).unwrap(), b"input events");
        assert!(!shadowless_input::sidecar_path(&clips.join(&moved1)).exists());

        let moved3 = recategorize_clip(&clips, &moved2, "Desktop").unwrap();
        assert_eq!(moved3, "Replay_1.mp4");
        assert!(clips.join("Replay_1.mp4").is_file());
        assert!(shadowless_media::marker_sidecar_path(&clips.join("Replay_1.mp4")).is_file());
        assert_eq!(fs::read(shadowless_input::sidecar_path(&clip)).unwrap(), b"input events");
    }

    #[test]
    fn recategorize_preserves_companions_and_video_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let clip = tmp.path().join("Replay_1.mp4");
        fs::write(&clip, b"video").unwrap();
        let markers = shadowless_media::marker_sidecar_path(&clip);
        let inputs = shadowless_input::sidecar_path(&clip);
        fs::write(&markers, b"markers").unwrap();
        fs::write(&inputs, b"events").unwrap();
        for fail_at in [1, 2] {
            let result = recategorize_with(tmp.path(), "Replay_1.mp4", "Arcade", |index, _| {
                if index == fail_at { Err(io::Error::other("injected failure")) } else { Ok(()) }
            });
            assert!(result.unwrap_err().to_string().contains("injected failure"));
            assert_eq!(fs::read(&clip).unwrap(), b"video");
            assert_eq!(fs::read(&markers).unwrap(), b"markers");
            assert_eq!(fs::read(&inputs).unwrap(), b"events");
            assert_eq!(fs::read_dir(tmp.path().join("Arcade")).unwrap().count(), 0);
        }
    }

    #[test]
    fn recategorize_does_not_overwrite_orphan_inputs_or_racing_collisions() {
        let tmp = tempfile::tempdir().unwrap();
        let clip = tmp.path().join("Replay_1.mp4");
        fs::write(&clip, b"video").unwrap();
        fs::write(shadowless_input::sidecar_path(&clip), b"events").unwrap();
        fs::create_dir(tmp.path().join("Arcade")).unwrap();
        let orphan = tmp.path().join("Arcade/Replay_1.mp4.inputs.json");
        fs::write(&orphan, b"orphan").unwrap();
        let mut collide = true;
        let moved = recategorize_with(tmp.path(), "Replay_1.mp4", "Arcade", |index, destination| {
            if index == 1 && collide { fs::write(destination, b"collision")?; collide = false; }
            Ok(())
        }).unwrap();
        assert_eq!(moved, "Arcade/Replay_1-2.mp4");
        assert_eq!(fs::read(orphan).unwrap(), b"orphan");
        assert_eq!(fs::read(tmp.path().join("Arcade/Replay_1-1.mp4")).unwrap(), b"collision");
        assert_eq!(fs::read(shadowless_input::sidecar_path(&tmp.path().join(moved))).unwrap(), b"events");
    }

    #[cfg(unix)]
    #[test]
    fn recategorize_rejects_linked_destination_and_companions() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let clip = tmp.path().join("Replay_1.mp4");
        fs::write(&clip, b"video").unwrap();
        symlink(outside.path(), tmp.path().join("Arcade")).unwrap();
        assert!(recategorize_clip(tmp.path(), "Replay_1.mp4", "Arcade").is_err());
        assert!(clip.exists());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        fs::remove_file(tmp.path().join("Arcade")).unwrap();
        symlink(&clip, shadowless_input::sidecar_path(&clip)).unwrap();
        assert!(recategorize_clip(tmp.path(), "Replay_1.mp4", "Other").is_err());
        assert_eq!(fs::read(clip).unwrap(), b"video");
    }

    #[cfg(windows)]
    #[test]
    fn recategorize_rejects_junction_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Replay_1.mp4"), b"video").unwrap();
        let link = tmp.path().join("Arcade");
        let status = std::process::Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command",
            "New-Item -ItemType Junction -Path $env:SHADOWLESS_TEST_LINK -Target $env:SHADOWLESS_TEST_TARGET -ErrorAction Stop | Out-Null"])
            .env("SHADOWLESS_TEST_LINK", &link).env("SHADOWLESS_TEST_TARGET", outside.path()).status().unwrap();
        assert!(status.success());
        assert!(recategorize_clip(tmp.path(), "Replay_1.mp4", "Arcade").is_err());
        assert!(tmp.path().join("Replay_1.mp4").exists());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        fs::remove_dir(link).unwrap();
    }

    mod pbt {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn folder_name_invariants_and_idempotence(raw in ".*") {
                if let Some(name) = folder_name(&raw) {
                    prop_assert!(!name.is_empty());
                    prop_assert!(name.len() <= 255);
                    prop_assert!(name.chars().count() <= 64);
                    prop_assert!(!name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')));
                    prop_assert!(!name.starts_with('.') && !name.ends_with('.'));
                    prop_assert_eq!(name.trim(), name.as_str());
                    prop_assert_ne!(name.as_str(), ".");
                    prop_assert_ne!(name.as_str(), "..");
                    prop_assert!(!is_reserved_device(&name));
                    // Idempotence: sanitizing an already-sanitized name produces the exact same string.
                    let again = folder_name(&name);
                    prop_assert_eq!(again.as_deref(), Some(name.as_str()));
                }
            }

            #[test]
            fn folder_name_rejects_dots_and_whitespace_only(raw in "[. \t\r\n/\\\\:*?\"<>|]{0,80}") {
                prop_assert_eq!(folder_name(&raw), None);
            }

            #[test]
            fn folder_name_rejects_windows_reserved_devices(
                stem in prop_oneof![
                    Just("CON"), Just("con"), Just("PRN"), Just("aux"), Just("NUL"),
                    Just("COM1"), Just("com9"), Just("LPT1"), Just("lpt9"),
                ],
                ext in "(\\.[a-zA-Z0-9]{0,5})?"
            ) {
                let candidate = format!("{stem}{ext}");
                prop_assert_eq!(folder_name(&candidate), None);
            }
        }
    }
}

//! Windows selective `.zst` / delta staging and external swap helper with `.bak` rollback.

use crate::manifest::{safe_rel_path, valid_sha256, WindowsChannelUpdate};
use crate::zstd_patch::{apply_zstd_patch, decompress_zst};
use crate::{download_asset_bytes, sha256_hex, Phase, Transport};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedFileEntry {
    pub rel_path: String,
    pub staged_path: PathBuf,
    pub target_path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsUpdatePlan {
    pub version: String,
    pub build: u64,
    pub install_dir: PathBuf,
    pub stage_dir: PathBuf,
    #[serde(default)]
    pub wait_pids: Vec<u32>,
    #[serde(default)]
    pub relaunch_exe: Option<PathBuf>,
    pub entries: Vec<StagedFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowsStageOutcome {
    /// All changed binaries are staged and SHA-256 verified; `plan_path` is ready for the external helper.
    Staged {
        plan_path: PathBuf,
        changed_files: usize,
        downloaded_bytes: u64,
    },
    /// Local files already match every entry in the manifest.
    AlreadyCurrent,
    /// Cannot apply lightweight patch (e.g. `runtime_epoch` changed or verification failed); fall back to full package.
    FallbackFull(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateResult {
    pub version: String,
    pub build: u64,
    pub applied: bool,
    pub message: String,
}

/// A terminal receipt survives Core shutdown and is displayed on the next launch.
pub fn read_update_result(install_dir: &Path) -> Option<UpdateResult> {
    let mut file = checked_file(&install_dir.join(".shadowless-update-result.json")).ok()?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file).take(16 * 1024 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= 16 * 1024).then(|| serde_json::from_slice(&bytes).ok()).flatten()
}

fn write_update_result(plan: &WindowsUpdatePlan, result: &Result<ApplyOutcome, String>) -> Result<(), String> {
    let receipt = UpdateResult {
        version: plan.version.clone(), build: plan.build, applied: result.is_ok(),
        message: match result { Ok(_) => "Update applied. Restarted Shadowless uses the new files.".into(), Err(error) => error.chars().take(2048).collect() },
    };
    let destination = plan.install_dir.join(".shadowless-update-result.json");
    let temporary = plan.install_dir.join(format!(".shadowless-update-result-{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec(&receipt).map_err(|e| e.to_string())?;
    let write = file.write_all(&bytes).and_then(|_| file.sync_all());
    drop(file);
    let write = write.and_then(|_| fs::rename(&temporary, destination));
    if write.is_err() { let _ = fs::remove_file(&temporary); }
    write.map_err(|e| format!("Cannot save update result: {e}"))
}

/// Estimates how many bytes a selective/delta Windows update will download against `install_dir`.
/// Returns `None` if `runtime_epoch` differs or `files` is empty (meaning full fallback is needed).
pub fn estimate_windows_download_size(
    update: &WindowsChannelUpdate,
    install_dir: &Path,
    local_runtime_epoch: &str,
) -> Option<u64> {
    if update.runtime_epoch != local_runtime_epoch || update.files.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for entry in &update.files {
        let rel = safe_rel_path(&entry.path)?;
        let target = install_dir.join(&rel);
        let local_hash = file_sha256(&target).ok();
        if local_hash.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(&entry.sha256)) {
            continue;
        }
        if let Some(delta) = &entry.delta {
            if local_hash
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(&delta.from_sha256))
            {
                total = total.saturating_add(delta.size);
                continue;
            }
        }
        total = total.saturating_add(entry.zst_size);
    }
    Some(total)
}

/// Stages changed Windows binaries into `stage_dir`, verifying SHA-256 of every final binary before returning.
/// Any error or epoch mismatch cleans up `stage_dir` and returns `WindowsStageOutcome::FallbackFull`.
pub fn stage_windows_update(
    transport: &dyn Transport,
    update: &WindowsChannelUpdate,
    install_dir: &Path,
    local_runtime_epoch: &str,
    stage_dir: &Path,
    wait_pids: Vec<u32>,
    relaunch_exe: Option<PathBuf>,
    on_phase: &mut dyn FnMut(Phase),
) -> WindowsStageOutcome {
    if let Err(reason) = require_user_update(false) {
        return WindowsStageOutcome::FallbackFull(reason);
    }
    stage_windows_update_inner(transport, update, install_dir, local_runtime_epoch, stage_dir, wait_pids, relaunch_exe, on_phase)
}

fn stage_windows_update_inner(
    transport: &dyn Transport,
    update: &WindowsChannelUpdate,
    install_dir: &Path,
    local_runtime_epoch: &str,
    stage_dir: &Path,
    wait_pids: Vec<u32>,
    relaunch_exe: Option<PathBuf>,
    on_phase: &mut dyn FnMut(Phase),
) -> WindowsStageOutcome {
    let _install_guard = match checked_directories(install_dir) {
        Ok(guard) => guard,
        Err(reason) => return WindowsStageOutcome::FallbackFull(reason),
    };
    if !dir_is_writable(install_dir) {
        return WindowsStageOutcome::FallbackFull("Use the full installer to update this installation.".into());
    }
    if update.runtime_epoch != local_runtime_epoch {
        return WindowsStageOutcome::FallbackFull(format!(
            "runtime_epoch changed ({local_runtime_epoch} -> {})",
            update.runtime_epoch
        ));
    }
    if update.files.is_empty() {
        return WindowsStageOutcome::FallbackFull("manifest has no selective file entries".into());
    }

    // Never reuse or remove an existing staging tree, including one planted by another process.
    if let Err(e) = fs::create_dir(stage_dir) {
        return WindowsStageOutcome::FallbackFull(format!("cannot create staging directory: {e}"));
    }

    let result = (|| -> Result<WindowsStageOutcome, String> {
        let mut entries = Vec::new();
        let mut downloaded_bytes = 0u64;

        for file in &update.files {
            let rel = safe_rel_path(&file.path)
                .ok_or_else(|| format!("unsafe path in manifest: {}", file.path))?;
            let target_path = install_dir.join(&rel);
            // A newly introduced directory needs the full package; detect it before offering a staged install.
            let _target_guard = checked_directories(target_path.parent().ok_or("Missing target directory")?)?;
            let local_hash = file_sha256(&target_path).ok();

            if local_hash
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(&file.sha256))
            {
                continue;
            }

            on_phase(Phase::Downloading);
            let mut final_bytes: Option<Vec<u8>> = None;

            if let Some(delta) = &file.delta {
                if local_hash
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(&delta.from_sha256))
                {
                    if let Ok(local_bytes) = fs::read(&target_path) {
                        if let Ok(delta_bytes) = download_asset_bytes(
                            transport,
                            &delta.url,
                            delta.size,
                            "delta download failed",
                        ) {
                            on_phase(Phase::Verifying);
                            let delta_ok = sha256_hex(&mut &delta_bytes[..])
                                .is_ok_and(|h| h.eq_ignore_ascii_case(&delta.sha256));
                            if delta_ok {
                                if let Ok(patched) =
                                    apply_zstd_patch(&local_bytes, &delta_bytes, file.size)
                                {
                                    if patched.len() as u64 == file.size
                                        && sha256_hex(&mut &patched[..])
                                            .is_ok_and(|h| h.eq_ignore_ascii_case(&file.sha256))
                                    {
                                        downloaded_bytes =
                                            downloaded_bytes.saturating_add(delta_bytes.len() as u64);
                                        final_bytes = Some(patched);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let final_bytes = match final_bytes {
                Some(bytes) => bytes,
                None => {
                    on_phase(Phase::Downloading);
                    let zst_bytes = download_asset_bytes(
                        transport,
                        &file.zst_url,
                        file.zst_size,
                        "compressed file download failed",
                    )?;
                    on_phase(Phase::Verifying);
                    let zst_hash = sha256_hex(&mut &zst_bytes[..])
                        .map_err(|e| format!("hash error: {e}"))?;
                    if !zst_hash.eq_ignore_ascii_case(&file.zst_sha256) {
                        return Err(format!("zst SHA-256 mismatch for {}", file.path));
                    }
                    let decoded = decompress_zst(&zst_bytes, file.size)?;
                    if decoded.len() as u64 != file.size {
                        return Err(format!("decompressed size mismatch for {}", file.path));
                    }
                    let out_hash = sha256_hex(&mut &decoded[..])
                        .map_err(|e| format!("hash error: {e}"))?;
                    if !out_hash.eq_ignore_ascii_case(&file.sha256) {
                        return Err(format!("final SHA-256 mismatch for {}", file.path));
                    }
                    downloaded_bytes = downloaded_bytes.saturating_add(zst_bytes.len() as u64);
                    decoded
                }
            };

            let staged_path = stage_dir.join("files").join(&rel);
            if let Some(parent) = staged_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create staging subdir: {e}"))?;
            }
            let mut out = File::create(&staged_path)
                .map_err(|e| format!("cannot write staged file {}: {e}", file.path))?;
            out.write_all(&final_bytes)
                .and_then(|_| out.sync_all())
                .map_err(|e| format!("cannot flush staged file {}: {e}", file.path))?;

            entries.push(StagedFileEntry {
                rel_path: file.path.clone(),
                staged_path,
                target_path,
                sha256: file.sha256.to_ascii_lowercase(),
            });
        }

        if entries.is_empty() {
            let _ = fs::remove_dir_all(stage_dir);
            return Ok(WindowsStageOutcome::AlreadyCurrent);
        }

        let plan = WindowsUpdatePlan {
            version: update.version.clone(),
            build: update.build,
            install_dir: install_dir.to_path_buf(),
            stage_dir: stage_dir.to_path_buf(),
            wait_pids,
            relaunch_exe,
            entries,
        };
        let plan_path = stage_dir.join("plan.json");
        let json = serde_json::to_vec_pretty(&plan)
            .map_err(|e| format!("cannot serialize update plan: {e}"))?;
        fs::write(&plan_path, json).map_err(|e| format!("cannot write update plan: {e}"))?;

        Ok(WindowsStageOutcome::Staged {
            plan_path,
            changed_files: plan.entries.len(),
            downloaded_bytes,
        })
    })();

    match result {
        Ok(outcome) => outcome,
        Err(reason) => {
            let _ = fs::remove_dir_all(stage_dir);
            WindowsStageOutcome::FallbackFull(reason)
        }
    }
}

/// Applies a staged `WindowsUpdatePlan`:
/// 1. Validates plan paths & re-verifies SHA-256 of every staged binary.
/// 2. Waits for `wait_pids` to exit (Windows).
/// 3. Refuses elevated execution; protected installations must use the full installer.
/// 4. Swaps each target with a `.shadowless-bak` backup and rolls back automatically on any failure.
/// 5. Cleans up backups/staging and relaunches `relaunch_exe` when `relaunch` is true.
pub fn apply_windows_update_plan(
    plan_path: &Path,
    elevated: bool,
    relaunch: bool,
) -> Result<ApplyOutcome, String> {
    require_user_update(elevated)?;
    let _parents = checked_directories(plan_path.parent().ok_or("Missing plan directory")?)?;
    let mut file = checked_file(plan_path)?;
    let mut raw = Vec::new();
    Read::by_ref(&mut file).take(1024 * 1024 + 1).read_to_end(&mut raw)
        .map_err(|e| format!("Cannot read update plan: {e}"))?;
    if raw.len() > 1024 * 1024 { return Err("Update plan is too large.".into()); }
    let plan: WindowsUpdatePlan =
        serde_json::from_slice(&raw).map_err(|e| format!("Invalid update plan: {e}"))?;
    drop(file);
    // Write the terminal receipt before launching the new Core, which reads it at startup.
    let result = apply_plan_struct(&plan, plan_path, elevated, false, None);
    let receipt = write_update_result(&plan, &result);
    result?;
    receipt?;
    if relaunch {
        if let Some(exe) = &plan.relaunch_exe {
            std::process::Command::new(exe).spawn().map_err(|e| format!("Update applied, but relaunch failed: {e}"))?;
        }
    }
    Ok(ApplyOutcome::Applied)
}

fn apply_plan_struct(
    plan: &WindowsUpdatePlan,
    plan_path: &Path,
    _elevated: bool,
    relaunch: bool,
    fail_on_rel_path: Option<&str>,
) -> Result<ApplyOutcome, String> {
    if plan.entries.is_empty() {
        return Err("Update plan has no files to apply.".into());
    }
    let mut directories = checked_directories(&plan.install_dir)?;
    directories.extend(checked_directories(&plan.stage_dir)?);
    if plan_path != plan.stage_dir.join("plan.json") {
        return Err("Update plan is outside its staging directory.".into());
    }
    if let Some(exe) = &plan.relaunch_exe {
        if exe != &plan.install_dir.join("Shadowless.exe") {
            return Err("Invalid update relaunch executable.".into());
        }
    }

    // Validate every entry and re-verify staged SHA-256 before touching install_dir.
    let mut staged = Vec::new();
    let mut targets = std::collections::HashSet::new();
    for entry in &plan.entries {
        let rel = safe_rel_path(&entry.rel_path)
            .ok_or_else(|| format!("Unsafe path in update plan: {}", entry.rel_path))?;
        let expected_target = plan.install_dir.join(&rel);
        if entry.target_path != expected_target || !targets.insert(rel.to_string_lossy().to_ascii_lowercase()) {
            return Err(format!("Target path mismatch for {}", entry.rel_path));
        }
        if entry.staged_path != plan.stage_dir.join("files").join(&rel) {
            return Err(format!("Staged path mismatch for {}", entry.rel_path));
        }
        directories.extend(checked_directories(entry.staged_path.parent().ok_or("Missing staged parent")?)?);
        // Targets are existing bundle directories; the updater cannot create arbitrary directory trees.
        directories.extend(checked_directories(entry.target_path.parent().ok_or("Missing target parent")?)?);
        if let Ok(meta) = fs::symlink_metadata(&entry.target_path) {
            if !regular(&meta) { return Err("Update target must be a regular file.".into()); }
        }
        if !valid_sha256(&entry.sha256) {
            return Err(format!("Invalid SHA-256 in update plan for {}", entry.rel_path));
        }
        let mut source = checked_file(&entry.staged_path)?;
        let actual = sha256_hex(&mut source)
            .map_err(|e| format!("Cannot hash staged file {}: {e}", entry.rel_path))?;
        if !actual.eq_ignore_ascii_case(&entry.sha256) {
            return Err(format!(
                "Staged SHA-256 verification failed for {}; installation untouched.",
                entry.rel_path
            ));
        }
        source.rewind().map_err(|e| e.to_string())?;
        staged.push(source);
    }

    #[cfg(windows)]
    {
        let mut pids = plan.wait_pids.clone();
        pids.extend(installed_process_ids(&plan.install_dir)?);
        pids.sort_unstable();
        pids.dedup();
        wait_for_pids(&pids)?;
    }

    if !dir_is_writable(&plan.install_dir) {
        return Err("Install directory is not writable; use the full installer.".into());
    }

    // Swap with automatic rollback.
    let mut backups: Vec<(PathBuf, PathBuf)> = Vec::new(); // (target, bak)
    let mut created: Vec<PathBuf> = Vec::new(); // newly placed targets

    let swap_result: Result<(), String> = (|| {
        for (entry, source) in plan.entries.iter().zip(&mut staged) {
            if fail_on_rel_path == Some(entry.rel_path.as_str()) {
                return Err(format!("Simulated swap failure on {}", entry.rel_path));
            }
            if entry.target_path.exists() {
                let bak = backup_path(&entry.target_path);
                if bak.symlink_metadata().is_ok() {
                    return Err(format!("A previous update backup exists for {}", entry.rel_path));
                }
                rename_with_retry(&entry.target_path, &bak).map_err(|e| {
                    format!("Cannot back up {} before replacing: {e}", entry.rel_path)
                })?;
                backups.push((entry.target_path.clone(), bak));
            }
            let mut target = fs::OpenOptions::new().write(true).create_new(true).open(&entry.target_path)
                .map_err(|e| format!("Cannot create {}: {e}", entry.rel_path))?;
            // Register after exclusive creation so rollback never removes somebody else's collision.
            created.push(entry.target_path.clone());
            if let Err(e) = std::io::copy(source, &mut target).and_then(|_| target.sync_all()) {
                return Err(format!("Cannot install {}: {e}", entry.rel_path));
            }
        }
        Ok(())
    })();

    if let Err(err) = swap_result {
        // Automatic rollback: remove newly installed files and restore every backup.
        let mut failures = Vec::new();
        for path in created.iter().rev() {
            if let Err(e) = fs::remove_file(path) {
                if e.kind() != std::io::ErrorKind::NotFound { failures.push(e.to_string()); }
            }
        }
        for (target, bak) in backups.iter().rev() {
            if let Err(e) = rename_with_retry(bak, target) { failures.push(e.to_string()); }
        }
        if !failures.is_empty() { return Err(format!("{err}; rollback incomplete: {}. Backups were preserved.", failures.join("; "))); }
        return Err(format!("{err}; rolled back to previous binaries."));
    }

    // Cleanup backups (best-effort).
    for (_, bak) in &backups {
        let _ = fs::remove_file(bak);
    }

    if relaunch {
        if let Some(exe) = &plan.relaunch_exe {
            if exe.is_file() {
                let _ = std::process::Command::new(exe).spawn();
            }
        }
    }

    drop(staged);
    drop(directories);
    // Clean up staging files (the running helper exe itself may stay locked on Windows until next temp cleanup).
    let _ = fs::remove_dir_all(plan.stage_dir.join("files"));
    let _ = fs::remove_file(plan_path);

    Ok(ApplyOutcome::Applied)
}

fn backup_path(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".shadowless-bak");
    target.with_file_name(name)
}

fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut f = File::open(path)?;
    sha256_hex(&mut f)
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".shadowless-write-probe-{}", std::process::id()));
    match fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..20 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 19 {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            }
        }
    }
    Err(last_err.unwrap())
}

#[cfg(windows)]
fn wait_for_pids(pids: &[u32]) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    for &pid in pids {
        if pid == 0 || pid == std::process::id() {
            return Err("Invalid process in update wait list.".into());
        }
        // SAFETY: the returned handle is used only for synchronization and closed on every path.
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                let error = std::io::Error::last_os_error();
                // A process that already exited has no process object to open.
                if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) { continue; }
                return Err(format!("Cannot confirm that process {pid} stopped: {error}"));
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                CloseHandle(handle);
                return Err(format!("Timed out waiting for Shadowless process {pid} to exit. Close Shadowless and try again."));
            }
            let timeout_ms = remaining.as_millis().min(u32::MAX as u128) as u32;
            let result = WaitForSingleObject(handle, timeout_ms);
            CloseHandle(handle);
            if result == WAIT_TIMEOUT {
                return Err(format!("Timed out waiting for Shadowless process {pid} to exit. Close Shadowless and try again."));
            }
            if result != WAIT_OBJECT_0 { return Err(format!("Cannot confirm that process {pid} stopped.")); }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn installed_process_ids(install: &Path) -> Result<Vec<u32>, String> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    let root = install.canonicalize().map_err(|e| e.to_string())?;
    let prefix = format!("{}\\", root.to_string_lossy().trim_end_matches('\\').to_lowercase());
    // SAFETY: snapshot and process handles are checked and owned for the duration of their queries.
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if handle == INVALID_HANDLE_VALUE { return Err(std::io::Error::last_os_error().to_string()); }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut active = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    let mut pids = Vec::new();
    while active != 0 {
        let end = entry.szExeFile.iter().position(|v| *v == 0).unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "shadowless.exe"
                | "shadowless-core.exe"
                | "shadowless-app.exe"
                | "shadowless-overlay.exe"
                | "shadowless-core-proto.exe"
                | "overlay-win.exe"
                | "shadowless.enginehost.exe"
        ) {
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID) };
            if handle.is_null() {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32) {
                    return Err(format!("Cannot inspect running {name}: {error}"));
                }
            } else {
                let process = unsafe { OwnedHandle::from_raw_handle(handle) };
                let mut buffer = vec![0u16; 32768];
                let mut size = buffer.len() as u32;
                if unsafe { QueryFullProcessImageNameW(process.as_raw_handle(), 0, buffer.as_mut_ptr(), &mut size) } == 0 {
                    return Err(format!("Cannot identify running {name}. Close Shadowless and try again."));
                }
                let path = PathBuf::from(String::from_utf16_lossy(&buffer[..size as usize]));
                if path.canonicalize().is_ok_and(|path| path.to_string_lossy().to_lowercase().starts_with(&prefix)) {
                    pids.push(entry.th32ProcessID);
                }
            }
        }
        active = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) { return Err(error.to_string()); }
    Ok(pids)
}

pub fn require_unelevated_update() -> Result<(), String> {
    require_user_update(false)
}

/// Plans and staged binaries belong to an ordinary user. Never process them with administrator rights.
fn require_user_update(requested_elevation: bool) -> Result<(), String> {
    if requested_elevation || process_elevated().map_err(|e| format!("Cannot check updater privileges: {e}"))? {
        return Err("Selective updates must run without administrator privileges. Use the full installer.".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn process_elevated() -> std::io::Result<bool> { Ok(false) }

#[cfg(windows)]
fn process_elevated() -> std::io::Result<bool> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = std::ptr::null_mut();
    // SAFETY: the output token handle is owned on success and immediately wrapped for RAII.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut bytes = 0;
    // SAFETY: elevation is aligned writable storage of the advertised size.
    if unsafe { GetTokenInformation(token.as_raw_handle(), TokenElevation, std::ptr::from_mut(&mut elevation).cast(),
        std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut bytes) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(elevation.TokenIsElevated != 0)
}

fn regular(meta: &fs::Metadata) -> bool {
    meta.is_file() && !is_link(meta)
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        return meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0;
    }
    #[cfg(not(windows))] meta.file_type().is_symlink()
}

/// On Windows, retain non-delete-shared directory handles until the transaction ends.
fn checked_directories(path: &Path) -> Result<Vec<File>, String> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err("Update directories must be absolute and contain no traversal.".into());
    }
    let mut guards = Vec::new();
    for parent in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let meta = fs::symlink_metadata(parent).map_err(|e| format!("Cannot inspect update directory: {e}"))?;
        if !meta.is_dir() || is_link(&meta) { return Err("Update directories must not contain links or reparse points.".into()); }
        #[cfg(windows)] {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};
            let file = fs::OpenOptions::new().access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(parent)
                .map_err(|e| format!("Cannot pin update directory: {e}"))?;
            if is_link(&file.metadata().map_err(|e| e.to_string())?) { return Err("Update directory changed to a reparse point.".into()); }
            guards.push(file);
        }
    }
    Ok(guards)
}

fn checked_file(path: &Path) -> Result<File, String> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)] {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        options.share_mode(FILE_SHARE_READ).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| format!("Cannot open update file: {e}"))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !regular(&meta) || meta.len() > crate::MAX_ASSET { return Err("Update source must be a bounded regular file.".into()); }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{AssetSpec, DeltaSpec, WindowsFileEntry, WindowsFullPackages};
    use crate::{FetchError, Response};
    use std::collections::HashMap;
    use std::process::Command;

    struct MapTransport(HashMap<String, Vec<u8>>);
    impl Transport for MapTransport {
        fn get(&self, url: &str, _: usize, _: bool) -> Result<Response, FetchError> {
            match self.0.get(url) {
                Some(body) => Ok(Response {
                    status: 200,
                    body: body.clone(),
                    next_page: false,
                    redirect: None,
                }),
                None => Ok(Response {
                    status: 404,
                    body: Vec::new(),
                    next_page: false,
                    redirect: None,
                }),
            }
        }
    }

    fn prepared_plan() -> (tempfile::TempDir, WindowsUpdatePlan, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let stage = dir.path().join("stage");
        fs::create_dir_all(install.join("runtime")).unwrap();
        fs::create_dir_all(stage.join("files/runtime")).unwrap();
        let target = install.join("runtime/core.exe");
        let staged = stage.join("files/runtime/core.exe");
        fs::write(&target, b"old").unwrap();
        fs::write(&staged, b"new").unwrap();
        let plan = WindowsUpdatePlan {
            version: "0.1.1".into(), build: 2, install_dir: install, stage_dir: stage.clone(),
            wait_pids: vec![], relaunch_exe: None,
            entries: vec![StagedFileEntry {
                rel_path: "runtime/core.exe".into(), target_path: target, staged_path: staged,
                sha256: sha256_hex(&mut &b"new"[..]).unwrap(),
            }],
        };
        let path = stage.join("plan.json");
        fs::write(&path, serde_json::to_vec(&plan).unwrap()).unwrap();
        (dir, plan, path)
    }

    #[test]
    fn elevated_helper_is_rejected_before_reading_a_plan() {
        let error = apply_windows_update_plan(Path::new("missing-plan.json"), true, true).unwrap_err();
        assert!(error.contains("without administrator privileges"), "{error}");
        if process_elevated().unwrap() {
            assert!(apply_windows_update_plan(Path::new("missing-plan.json"), false, true)
                .unwrap_err().contains("without administrator privileges"));
        }
    }

    #[test]
    fn manipulated_plan_paths_and_relaunch_are_rejected_without_replacing_files() {
        let (_dir, plan, path) = prepared_plan();
        let mut invalid = plan.clone();
        invalid.entries[0].staged_path = plan.install_dir.join("runtime/core.exe");
        assert!(apply_plan_struct(&invalid, &path, false, false, None).unwrap_err().contains("Staged path mismatch"));
        invalid = plan.clone();
        invalid.relaunch_exe = Some(plan.stage_dir.join("other.exe"));
        assert!(apply_plan_struct(&invalid, &path, false, false, None).unwrap_err().contains("relaunch"));
        invalid = plan.clone();
        invalid.entries.push(invalid.entries[0].clone());
        assert!(apply_plan_struct(&invalid, &path, false, false, None).unwrap_err().contains("Target path mismatch"));
        assert!(apply_plan_struct(&plan, &plan.install_dir.join("plan.json"), false, false, None).is_err());
        assert_eq!(fs::read(&plan.entries[0].target_path).unwrap(), b"old");
    }

    #[test]
    fn result_receipts_distinguish_failure_from_applied_updates() {
        let (_dir, plan, _path) = prepared_plan();
        write_update_result(&plan, &Err("synthetic failure".into())).unwrap();
        let failed = read_update_result(&plan.install_dir).unwrap();
        assert!(!failed.applied && failed.message == "synthetic failure");
        write_update_result(&plan, &Ok(ApplyOutcome::Applied)).unwrap();
        let applied = read_update_result(&plan.install_dir).unwrap();
        assert!(applied.applied);
        assert_eq!((applied.version, applied.build), ("0.1.1".into(), 2));
    }

    #[test]
    fn existing_staging_trees_are_never_removed_or_reused() {
        let (_dir, plan, _path) = prepared_plan();
        let update = WindowsChannelUpdate {
            version: plan.version.clone(), build: plan.build, runtime_epoch: "fixture".into(),
            files: vec![WindowsFileEntry {
                path: plan.entries[0].rel_path.clone(), sha256: plan.entries[0].sha256.clone(), size: 3,
                zst_url: "https://github.com/Zefth051/Shadowless/releases/download/v0.1.1/file.zst".into(),
                zst_sha256: plan.entries[0].sha256.clone(), zst_size: 3, delta: None,
            }], full: dummy_full(),
        };
        let result = stage_windows_update_inner(&MapTransport(HashMap::new()), &update,
            &plan.install_dir, "fixture", &plan.stage_dir, vec![], None, &mut |_| {});
        assert!(matches!(result, WindowsStageOutcome::FallbackFull(reason) if reason.contains("cannot create staging")));
        assert_eq!(fs::read(&plan.entries[0].staged_path).unwrap(), b"new");
        assert_eq!(fs::read(&plan.entries[0].target_path).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[test]
    fn staged_file_cannot_be_modified_or_exchanged_after_verification() {
        let (_dir, plan, _path) = prepared_plan();
        let path = &plan.entries[0].staged_path;
        let file = checked_file(path).unwrap();
        assert!(fs::write(path, b"tampered").is_err());
        assert!(fs::rename(path, path.with_extension("moved")).is_err());
        drop(file);
        assert_eq!(fs::read(path).unwrap(), b"new");
    }

    #[cfg(windows)]
    #[test]
    fn updater_rejects_a_junction_in_the_staging_tree() {
        let (_dir, plan, path) = prepared_plan();
        let external = tempfile::tempdir().unwrap();
        fs::write(external.path().join("core.exe"), b"new").unwrap();
        let parent = plan.entries[0].staged_path.parent().unwrap();
        fs::remove_file(&plan.entries[0].staged_path).unwrap();
        fs::remove_dir(parent).unwrap();
        let status = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command",
            "New-Item -ItemType Junction -Path $env:SHADOWLESS_TEST_LINK -Target $env:SHADOWLESS_TEST_TARGET -ErrorAction Stop | Out-Null"])
            .env("SHADOWLESS_TEST_LINK", parent).env("SHADOWLESS_TEST_TARGET", external.path()).status().unwrap();
        assert!(status.success());
        assert!(apply_plan_struct(&plan, &path, false, false, None).unwrap_err().contains("links or reparse points"));
        assert_eq!(fs::read(&plan.entries[0].target_path).unwrap(), b"old");
        assert_eq!(fs::read(external.path().join("core.exe")).unwrap(), b"new");
        fs::remove_dir(parent).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn update_waits_until_the_process_exits_and_rejects_its_own_pid() {
        let mut child = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Milliseconds 200"]).spawn().unwrap();
        wait_for_pids(&[child.id()]).unwrap();
        assert!(child.try_wait().unwrap().is_some());
        assert!(wait_for_pids(&[std::process::id()]).is_err());
        assert!(wait_for_pids(&[0]).is_err());
    }

    fn zstd_compress(data: &[u8]) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("in.bin");
        let dst = dir.path().join("out.zst");
        fs::write(&src, data).unwrap();
        let st = Command::new("zstd")
            .args(["-q", "-f", "-3"])
            .arg(&src)
            .arg("-o")
            .arg(&dst)
            .status()
            .unwrap();
        assert!(st.success());
        fs::read(&dst).unwrap()
    }

    fn zstd_delta(base: &[u8], target: &[u8]) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let b = dir.path().join("base.bin");
        let t = dir.path().join("target.bin");
        let d = dir.path().join("delta.zst");
        fs::write(&b, base).unwrap();
        fs::write(&t, target).unwrap();
        let st = Command::new("zstd")
            .args(["-q", "-f", "-3", "--long=27"])
            .arg(format!("--patch-from={}", b.display()))
            .arg(&t)
            .arg("-o")
            .arg(&d)
            .status()
            .unwrap();
        assert!(st.success());
        fs::read(&d).unwrap()
    }

    fn dummy_full() -> WindowsFullPackages {
        let h = sha256_hex(&mut &b"full"[..]).unwrap();
        WindowsFullPackages {
            setup: AssetSpec {
                url: "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/Shadowless-0.4.1-Setup-win-x64.exe".into(),
                sha256: h.clone(),
                size: 4,
            },
            portable: AssetSpec {
                url: "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/Shadowless-0.4.1-Portable-win-x64.zip".into(),
                sha256: h,
                size: 4,
            },
        }
    }

    #[test]
    fn selective_and_delta_staging_skips_unchanged_and_swaps_cleanly() {
        if Command::new("zstd").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let stage = dir.path().join("stage");
        fs::create_dir_all(install.join("runtime")).unwrap();

        let unchanged = b"overlay-unchanged-binary".to_vec();
        let old_core = b"core-v1-payload-with-shared-prefix-0123456789abcdef".to_vec();
        let new_core = b"core-v2-payload-with-shared-prefix-0123456789abcdef-fix".to_vec();
        let new_launcher = b"launcher-v2-new-binary".to_vec();

        fs::write(install.join("runtime/shadowless-overlay.exe"), &unchanged).unwrap();
        fs::write(install.join("runtime/shadowless-core.exe"), &old_core).unwrap();
        fs::write(install.join("Shadowless.exe"), b"launcher-v1").unwrap();

        let core_delta = zstd_delta(&old_core, &new_core);
        let core_zst = zstd_compress(&new_core);
        let launcher_zst = zstd_compress(&new_launcher);
        let overlay_zst = zstd_compress(&unchanged);

        let delta_url = "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/core.delta.zst".to_string();
        let core_zst_url = "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/core.zst".to_string();
        let launcher_url = "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/launcher.zst".to_string();
        let overlay_url = "https://github.com/Zefth051/Shadowless/releases/download/v0.4.1/overlay.zst".to_string();

        let mut routes = HashMap::new();
        routes.insert(delta_url.clone(), core_delta.clone());
        routes.insert(launcher_url.clone(), launcher_zst.clone());
        // Intentionally do NOT add overlay_url: unchanged file must not be downloaded!

        let update = WindowsChannelUpdate {
            version: "0.4.1".into(),
            build: 2,
            runtime_epoch: "0.4.1-r1".into(),
            files: vec![
                WindowsFileEntry {
                    path: "runtime/shadowless-overlay.exe".into(),
                    sha256: sha256_hex(&mut &unchanged[..]).unwrap(),
                    size: unchanged.len() as u64,
                    zst_url: overlay_url,
                    zst_sha256: sha256_hex(&mut &overlay_zst[..]).unwrap(),
                    zst_size: overlay_zst.len() as u64,
                    delta: None,
                },
                WindowsFileEntry {
                    path: "runtime/shadowless-core.exe".into(),
                    sha256: sha256_hex(&mut &new_core[..]).unwrap(),
                    size: new_core.len() as u64,
                    zst_url: core_zst_url,
                    zst_sha256: sha256_hex(&mut &core_zst[..]).unwrap(),
                    zst_size: core_zst.len() as u64,
                    delta: Some(DeltaSpec {
                        from_sha256: sha256_hex(&mut &old_core[..]).unwrap(),
                        url: delta_url,
                        sha256: sha256_hex(&mut &core_delta[..]).unwrap(),
                        size: core_delta.len() as u64,
                    }),
                },
                WindowsFileEntry {
                    path: "Shadowless.exe".into(),
                    sha256: sha256_hex(&mut &new_launcher[..]).unwrap(),
                    size: new_launcher.len() as u64,
                    zst_url: launcher_url,
                    zst_sha256: sha256_hex(&mut &launcher_zst[..]).unwrap(),
                    zst_size: launcher_zst.len() as u64,
                    delta: None,
                },
            ],
            full: dummy_full(),
        };

        let est = estimate_windows_download_size(&update, &install, "0.4.1-r1").unwrap();
        assert_eq!(est, (core_delta.len() + launcher_zst.len()) as u64);

        let outcome = stage_windows_update_inner(
            &MapTransport(routes),
            &update,
            &install,
            "0.4.1-r1",
            &stage,
            vec![],
            None,
            &mut |_| {},
        );
        let plan_path = match outcome {
            WindowsStageOutcome::Staged { plan_path, changed_files, downloaded_bytes } => {
                assert_eq!(changed_files, 2);
                assert_eq!(downloaded_bytes, (core_delta.len() + launcher_zst.len()) as u64);
                plan_path
            }
            other => panic!("expected Staged, got {other:?}"),
        };

        let plan: WindowsUpdatePlan = serde_json::from_slice(&fs::read(&plan_path).unwrap()).unwrap();
        assert_eq!(apply_plan_struct(&plan, &plan_path, false, false, None).unwrap(), ApplyOutcome::Applied);
        assert_eq!(fs::read(install.join("runtime/shadowless-overlay.exe")).unwrap(), unchanged);
        assert_eq!(fs::read(install.join("runtime/shadowless-core.exe")).unwrap(), new_core);
        assert_eq!(fs::read(install.join("Shadowless.exe")).unwrap(), new_launcher);
        assert!(!install.join("Shadowless.exe.shadowless-bak").exists());
    }

    #[test]
    fn runtime_epoch_mismatch_and_bad_hash_trigger_full_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let stage = dir.path().join("stage");
        fs::create_dir_all(&install).unwrap();

        let update = WindowsChannelUpdate {
            version: "0.4.1".into(),
            build: 3,
            runtime_epoch: "0.4.1-r2".into(),
            files: vec![],
            full: dummy_full(),
        };
        assert_eq!(estimate_windows_download_size(&update, &install, "0.4.1-r1"), None);
        let outcome = stage_windows_update_inner(
            &MapTransport(HashMap::new()),
            &update,
            &install,
            "0.4.1-r1",
            &stage,
            vec![],
            None,
            &mut |_| {},
        );
        assert!(matches!(outcome, WindowsStageOutcome::FallbackFull(_)));
    }

    #[test]
    fn swap_failure_rolls_back_all_previously_replaced_files() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join("install");
        let stage = dir.path().join("stage");
        fs::create_dir_all(install.join("runtime")).unwrap();
        fs::create_dir_all(stage.join("files/runtime")).unwrap();

        fs::write(install.join("Shadowless.exe"), b"old-launcher").unwrap();
        fs::write(install.join("runtime/shadowless-core.exe"), b"old-core").unwrap();
        fs::write(stage.join("files/Shadowless.exe"), b"new-launcher").unwrap();
        fs::write(stage.join("files/runtime/shadowless-core.exe"), b"new-core").unwrap();

        let plan = WindowsUpdatePlan {
            version: "0.4.1".into(),
            build: 2,
            install_dir: install.clone(),
            stage_dir: stage.clone(),
            wait_pids: vec![],
            relaunch_exe: None,
            entries: vec![
                StagedFileEntry {
                    rel_path: "Shadowless.exe".into(),
                    staged_path: stage.join("files/Shadowless.exe"),
                    target_path: install.join("Shadowless.exe"),
                    sha256: sha256_hex(&mut &b"new-launcher"[..]).unwrap(),
                },
                StagedFileEntry {
                    rel_path: "runtime/shadowless-core.exe".into(),
                    staged_path: stage.join("files/runtime/shadowless-core.exe"),
                    target_path: install.join("runtime/shadowless-core.exe"),
                    sha256: sha256_hex(&mut &b"new-core"[..]).unwrap(),
                },
            ],
        };
        let plan_path = stage.join("plan.json");
        fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();

        let err = apply_plan_struct(
            &plan,
            &plan_path,
            false,
            false,
            Some("runtime/shadowless-core.exe"),
        )
        .unwrap_err();
        assert!(err.contains("rolled back"), "{err}");
        assert_eq!(fs::read(install.join("Shadowless.exe")).unwrap(), b"old-launcher");
        assert_eq!(fs::read(install.join("runtime/shadowless-core.exe")).unwrap(), b"old-core");
    }
}

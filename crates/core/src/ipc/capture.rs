use super::{ClientId, Core, Feed, LINE_LIMIT};
use crate::settings::{Settings, CAPTURE_KEYS};
use contracts::{BackendError, CaptureCapabilities, CaptureMode, EffectiveCapture, Range, State};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

pub(super) struct ApplyError {
    code: &'static str,
    key: String,
    message: String,
}

impl ApplyError {
    fn new(code: &'static str, key: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            key: key.into(),
            message: message.into(),
        }
    }

    pub(super) fn into_backend(self) -> BackendError {
        BackendError::Transient(self.message)
    }

    fn line(self) -> String {
        format!(
            "err apply {}",
            json!({
                "code": self.code,
                "key": if self.key.len() <= 32 { self.key.as_str() } else { "" },
                "message": self.message.chars().take(512).collect::<String>(),
            })
        )
    }
}

impl Core {
    pub(super) fn capture_input(&mut self, id: ClientId, line: &str) -> bool {
        let mut tokens = line.split_ascii_whitespace();
        let mut result = match tokens.next() {
            Some("apply") => {
                let reply = match tokens
                    .map(|field| field.split_once('='))
                    .collect::<Option<Vec<_>>>()
                {
                    Some(fields) => self.apply_capture(&fields),
                    None => Err(ApplyError::new(
                        "syntax",
                        "",
                        "expected apply key=value ...",
                    )),
                };
                self.reply(id, reply.map_or_else(ApplyError::line, |()| "ok".into()));
                return true;
            }
            Some("capture-caps") => self.supervisor.capture_capabilities().map(|caps| {
                // Adopt a renamed-adapter identity here, on a request the UI itself made, not right after a start:
                // a failed capabilities round trip then can not take a just-started recorder host down with it.
                self.adopt_renamed_gpu(&caps);
                format!("capture-caps {}", capabilities_json(&caps))
            }),
            Some("capture-catalog") => {
                let offset = tokens.next().map_or(Ok(0), str::parse::<usize>);
                match offset {
                    Ok(offset) => self
                        .supervisor
                        .capture_capabilities()
                        .map(|caps| catalog_page(&caps, offset)),
                    Err(_) => Err(BackendError::Transient(
                        "expected a capture catalog offset".into(),
                    )),
                }
            }
            Some("capture-effective") => self
                .supervisor
                .effective_capture()
                .map(|config| format!("capture-effective {}", effective_json(config.as_deref()))),
            Some("capture-storage") => self.capture_storage(),
            Some("capture-settings") => {
                let fields = self.settings.capture_line();
                Ok(if fields.is_empty() {
                    "capture-settings".into()
                } else {
                    format!("capture-settings {fields}")
                })
            }
            _ => return false,
        };
        if tokens.next().is_some() {
            result = Err(BackendError::Transient("unexpected arguments".into()));
        }
        let frame = result.unwrap_or_else(|error| format!("err {error:?}"));
        self.reply(id, frame);
        true
    }

    pub(super) fn apply_capture(&mut self, fields: &[(&str, &str)]) -> Result<(), ApplyError> {
        if fields.is_empty() {
            return Err(ApplyError::new(
                "syntax",
                "",
                "expected apply key=value ...",
            ));
        }
        let mut next = self.settings.clone();
        let mut keys = BTreeSet::new();
        for &(key, value) in fields {
            if !CAPTURE_KEYS.contains(&key) {
                return Err(ApplyError::new(
                    "unknown-setting",
                    key,
                    "expected a capture setting",
                ));
            }
            if !keys.insert(key) {
                return Err(ApplyError::new(
                    "duplicate-setting",
                    key,
                    "setting appears twice",
                ));
            }
            next.set(key, value)
                .map_err(|error| ApplyError::new("invalid-value", key, error))?;
        }

        if keys.iter().any(|&key| key != "replay_on_launch") {
            let caps = self
                .supervisor
                .capture_capabilities()
                .map_err(|error| ApplyError::new("capabilities", "", error.to_string()))?;
            for &(key, _) in fields {
                validate(&next, &caps, key)?;
            }
        }

        self.persist_settings(&next)
            .map_err(|error| ApplyError::new("persist", "", error.to_string()))?;
        self.settings = next;
        if keys.contains("output_root") {
            self.output_override.clone_from(&self.settings.output_root);
            self.refresh_clips_dir();
        }
        if keys.contains("replay_secs") || keys.contains("size_limit_mb") {
            let config = self.overlay_config();
            self.broadcast(Feed::Overlay, &config);
        }
        Ok(())
    }

    /// After a successful start: when the Windows host found the saved GPU through its renamed-hardware fallback
    /// (same vendor/device/subsystem, new name hash), remember the new identity so the setting stays exact.
    pub(super) fn adopt_renamed_gpu(&mut self, caps: &contracts::CaptureCapabilities) {
        let Some(saved) = self.settings.capture_gpu.as_deref() else { return };
        let actual = caps.windows.as_ref().and_then(|w| w.render_adapter_id.clone());
        let Some(updated) = migrated_gpu_identity(saved, actual.as_deref()) else { return };
        let mut next = self.settings.clone();
        next.capture_gpu = Some(updated);
        if self.persist_settings(&next).is_ok() {
            self.settings = next;
        }
    }

    pub(super) fn persist_settings(&self, settings: &Settings) -> io::Result<()> {
        self.stage_settings(settings)?.map_or(Ok(()), crate::settings::StagedSettings::commit)
    }

    pub(super) fn stage_settings(&self, settings: &Settings) -> io::Result<Option<crate::settings::StagedSettings>> {
        // Keep the legacy settings reply usable even after several encoded paths are persisted.
        if "settings ".len() + settings.line().len() >= LINE_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "settings exceed the protocol line limit",
            ));
        }
        self.settings_path.as_deref().map(|path| settings.stage(path)).transpose()
    }

    pub(super) fn start_capture(&mut self, mode: CaptureMode) -> Result<(), BackendError> {
        self.refresh_clips_dir();
        let mut config = self.settings.requested_capture();
        // At rest the library uses either the validated override or the launch root.
        if config.output_root.as_ref() != self.clips_dir.as_ref() {
            config.output_root = None;
        }
        let audio = self.settings.requested_audio(&self.audio);
        let plan = audio.plan.clone();
        config.audio = Some(audio);
        self.supervisor.start_configured(mode, plan, config)
    }

    pub(super) fn stop_capture(&mut self) -> Result<(), BackendError> {
        self.supervisor.stop()?;
        self.finish_marked_recordings();
        self.refresh_clips_dir();
        Ok(())
    }

    pub(super) fn refresh_clips_dir(&mut self) {
        if matches!(self.supervisor.state(), State::Stopped | State::Failed) {
            let root = self
                .output_override
                .clone()
                .or_else(|| self.default_clips_dir.clone());
            if self.clips_dir != root {
                self.clips_dir = root;
                self.broadcast(Feed::Control, "event library-changed");
            }
        }
    }

    pub(super) fn load_output_override(&mut self) {
        if self.settings.output_root.is_some() {
            if let Ok(caps) = self.supervisor.capture_capabilities() {
                if validate(&self.settings, &caps, "output_root").is_ok() {
                    self.output_override.clone_from(&self.settings.output_root);
                }
            }
            self.refresh_clips_dir();
        }
    }

    fn capture_storage(&self) -> Result<String, BackendError> {
        let root = self.clips_dir.as_deref().ok_or(BackendError::Unsupported)?;
        let volume = root.ancestors().find(|dir| dir.is_dir()).unwrap_or(root);
        let (free, used, total) =
            disk_space(volume).map_err(|error| BackendError::Transient(error.to_string()))?;
        Ok(format!(
            "capture-storage {}",
            json!({
                "root": root.to_string_lossy(),
                "free_bytes": free,
                "used_bytes": used,
                "total_bytes": total,
            })
        ))
    }
}

fn validate(settings: &Settings, caps: &CaptureCapabilities, key: &str) -> Result<(), ApplyError> {
    let unsupported = || {
        ApplyError::new(
            "unsupported",
            key,
            "the backend did not advertise this choice",
        )
    };
    let range = || {
        ApplyError::new(
            "out-of-range",
            key,
            "value is outside the backend's advertised options",
        )
    };
    let within = |value: u32, limits: Option<Range>, choices: &[u32]| {
        let limits = limits.ok_or_else(unsupported)?;
        if limits.contains(value) && (choices.is_empty() || choices.contains(&value)) {
            Ok(())
        } else {
            Err(range())
        }
    };
    match key {
        "capture_source"
            if settings
                .capture_source
                .as_deref()
                .is_some_and(|v| !caps.supports_source(v)) =>
        {
            Err(unsupported())
        }
        // Windows-only choices: the backend must advertise the adapter (selectable, unambiguous) or the method.
        "capture_gpu" if settings.capture_gpu.is_some() => {
            let id = settings.capture_gpu.as_deref().unwrap_or_default();
            match &caps.windows {
                Some(w) if w.gpus.iter().any(|g| g.selectable && g.id == id) => Ok(()),
                _ => Err(unsupported()),
            }
        }
        "capture_method" if settings.capture_method.is_some() => {
            let method = settings.capture_method.as_deref().unwrap_or_default();
            match &caps.windows {
                Some(w) if w.capture_methods.iter().any(|m| m == method) => Ok(()),
                _ => Err(unsupported()),
            }
        }
        "codec"
            if settings
                .codec
                .as_ref()
                .is_some_and(|v| !caps.codecs.contains(v)) =>
        {
            Err(unsupported())
        }
        "container"
            if settings
                .container
                .as_ref()
                .is_some_and(|v| !caps.containers.contains(v)) =>
        {
            Err(unsupported())
        }
        "fps" => within(settings.fps.unwrap(), caps.fps, &caps.fps_values),
        "replay_secs" => within(
            settings.replay_secs.unwrap(),
            caps.replay_secs,
            &caps.replay_secs_values,
        ),
        "video_bitrate_kbps" => {
            let kbps = settings.video_bitrate_kbps.unwrap();
            within(kbps, caps.video_bitrate_kbps, &[])?;
            if kbps % caps.video_bitrate_step.max(1) != 0 {
                Err(range())
            } else {
                Ok(())
            }
        }
        "resolution"
            if settings
                .resolution
                .is_some_and(|v| !caps.supports_resolution(v)) =>
        {
            if caps.dimensions.is_none() && caps.resolutions.is_empty() {
                Err(unsupported())
            } else {
                Err(range())
            }
        }
        "output_root" if settings.output_root.is_some() => {
            if !caps.editable_output {
                return Err(unsupported());
            }
            let root = settings.output_root.as_deref().unwrap();
            validate_directory(root, caps.private_output)
                .map_err(|error| ApplyError::new("output-unavailable", key, error.to_string()))
        }
        "size_limit_mb" if !caps.size_limit_mb.is_empty() => {
            let mb = settings.look["size_limit_mb"].parse().unwrap();
            if caps.size_limit_mb.contains(&mb) {
                Ok(())
            } else {
                Err(range())
            }
        }
        _ => Ok(()),
    }
}

fn validate_directory(root: &Path, private: bool) -> io::Result<()> {
    // Reject a symlink at the leaf even when a trailing separator or "." was supplied.
    let root: std::path::PathBuf = root.components().collect();
    #[cfg(unix)]
    if private {
        crate::open_existing_private_directory(&root)?;
    }
    let _ = private;
    let meta = std::fs::symlink_metadata(&root)?;
    if !meta.is_dir() || crate::library::is_link(&meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output_root must be an existing directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(root.as_os_str().as_bytes())?;
        if unsafe {
            libc::faccessat(
                libc::AT_FDCWD,
                path.as_ptr(),
                libc::R_OK | libc::W_OK | libc::X_OK,
                libc::AT_EACCESS,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ADD_FILE, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
        };
        std::fs::OpenOptions::new()
            .access_mode(FILE_ADD_FILE | FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(root)?;
    }
    Ok(())
}

#[cfg(unix)]
fn disk_space(root: &Path) -> io::Result<(u64, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(root.as_os_str().as_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    let bytes = |blocks| u64::from(stats.f_frsize).saturating_mul(u64::from(blocks));
    Ok((
        bytes(stats.f_bavail),
        bytes(stats.f_blocks.saturating_sub(stats.f_bfree)),
        bytes(stats.f_blocks),
    ))
}

#[cfg(windows)]
fn disk_space(root: &Path) -> io::Result<(u64, u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let root: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
    let (mut free, mut total, mut total_free) = (0, 0u64, 0u64);
    if unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut total, &mut total_free) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((free, total.saturating_sub(total_free), total))
}

fn capabilities_json(caps: &CaptureCapabilities) -> Value {
    let range = |range: Option<Range>| range.map(|range| [range.min, range.max]);
    json!({
        "default_source": caps.default_source,
        "monitor_capture_method": caps.monitor_capture_method,
        "sources": caps.sources,
        "codecs": caps.codecs,
        "containers": caps.containers,
        "fps": range(caps.fps),
        "fps_values": caps.fps_values,
        "video_bitrate_kbps": range(caps.video_bitrate_kbps),
        "video_bitrate_step": caps.video_bitrate_step,
        "dimensions": range(caps.dimensions),
        "resolutions": caps.resolutions.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "replay_secs": range(caps.replay_secs),
        "replay_secs_values": caps.replay_secs_values,
        "size_limit_mb_values": caps.size_limit_mb,
        "editable_output": caps.editable_output,
        "private_output": caps.private_output,
        "windows": caps.windows.as_ref().map(windows_json),
    })
}

/// The identity to store when the host resolved `saved` to `actual`: only the name hash may differ. A different
/// vendor, device or subsystem is a different adapter and is never adopted.
fn migrated_gpu_identity(saved: &str, actual: Option<&str>) -> Option<String> {
    let actual = actual?;
    // A host reply is validated like user input: a malformed identity is never persisted.
    if !matches!(crate::settings::parse_gpu(actual), Ok(Some(_))) { return None; }
    let family = |id: &str| id.rfind(':').map(|cut| id[..=cut].to_owned());
    (saved != actual && family(saved).is_some() && family(saved) == family(actual)).then(|| actual.to_owned())
}

fn windows_json(w: &contracts::WindowsCaptureCapabilities) -> Value {
    json!({
        "gpus": w.gpus.iter().map(|g| json!({
            "id": g.id, "name": g.name, "vendor_id": g.vendor_id, "device_id": g.device_id,
            "subsystem_id": g.subsystem_id, "luid": g.luid, "kind": g.kind,
            "owns_displays": g.owns_displays, "selectable": g.selectable,
        })).collect::<Vec<_>>(),
        "capture_methods": w.capture_methods,
        "capture_methods_verified": w.capture_methods_verified,
        "restart_required": {"gpu": w.restart_required.gpu, "capture_method": w.restart_required.capture_method},
        "render_adapter_id": w.render_adapter_id,
        "render_adapter_luid": w.render_adapter_luid,
        "active_capture_method": w.active_capture_method,
        "encoder_device": w.encoder_device,
        "active_encoder": w.active_encoder,
        "encoders": w.encoders.as_ref().map(|list| list.iter().map(|e| json!({"id": e.id, "codec": e.codec, "family": e.family})).collect::<Vec<_>>()),
    })
}

fn catalog_page(caps: &CaptureCapabilities, offset: usize) -> String {
    let monitors = caps.monitors.iter().map(|m| {
        json!({
            "kind": "monitor", "id": m.id, "name": m.name, "width": m.resolution.width,
            "height": m.resolution.height, "primary": m.primary, "selectable": m.selectable,
        })
    });
    let gpus = caps
        .gpus
        .iter()
        .map(|g| json!({"kind": "gpu", "id": g.id, "name": g.name}));
    let encoders = caps
        .encoders
        .iter()
        .map(|id| json!({"kind": "encoder", "id": id}));
    let entries = monitors.chain(gpus).chain(encoders);
    let total = caps.monitors.len() + caps.gpus.len() + caps.encoders.len();
    let mut page = Vec::new();
    let mut bytes = 0;
    for entry in entries.skip(offset) {
        let len = entry.to_string().len() + 1;
        if bytes + len > LINE_LIMIT - 128 {
            if page.is_empty() {
                return "err capture catalog entry exceeds the protocol line limit".into();
            }
            break;
        }
        bytes += len;
        page.push(entry);
    }
    let next = offset.saturating_add(page.len());
    format!(
        "capture-catalog {}",
        json!({ "total": total, "next": (next < total).then_some(next), "entries": page })
    )
}

pub(super) fn effective_json(effective: Option<&EffectiveCapture>) -> Value {
    let Some(effective) = effective else {
        return Value::Null;
    };
    let config = &effective.config;
    json!({
        "capture_source": config.source,
        "capture_gpu": config.gpu,
        "capture_method": config.capture_method,
        "codec": config.codec,
        "container": config.container,
        "fps": config.fps,
        "video_bitrate_kbps": config.video_bitrate_kbps,
        "resolution": config.resolution.map(|v| v.to_string()),
        "replay_secs": config.replay_secs,
        "size_limit_mb": config.size_limit_mb,
        "output_root": config.output_root.as_ref().map(|p| p.to_string_lossy()),
        "adjusted": effective.adjusted,
    })
}

pub(super) fn bounded_frame(frame: String) -> String {
    if frame.len() < LINE_LIMIT {
        frame
    } else {
        "err response exceeds the protocol line limit".into()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_renamed_adapter_refreshes_the_saved_identity_but_a_different_one_never_does() {
        let old = format!("pci:10de:1f82:00001043:{}", "a".repeat(64));
        let renamed = format!("pci:10de:1f82:00001043:{}", "b".repeat(64));
        let other_subsystem = format!("pci:10de:1f82:00001044:{}", "b".repeat(64));
        let other_device = format!("pci:10de:2504:00001043:{}", "b".repeat(64));
        assert_eq!(super::migrated_gpu_identity(&old, Some(&renamed)), Some(renamed.clone()));
        assert_eq!(super::migrated_gpu_identity(&old, Some(&old)), None);
        assert_eq!(super::migrated_gpu_identity(&old, Some(&other_subsystem)), None);
        assert_eq!(super::migrated_gpu_identity(&old, Some(&other_device)), None);
        assert_eq!(super::migrated_gpu_identity(&old, None), None);
        assert_eq!(super::migrated_gpu_identity("garbage", Some(&renamed)), None);
    }

    use super::*;
    use contracts::{Monitor, Resolution};

    #[test]
    fn capture_catalog_pages_fit_the_line_limit_without_dropping_rows() {
        let caps = CaptureCapabilities {
            monitors: (0..80)
                .map(|i| Monitor {
                    id: format!("DP-{i}"),
                    name: format!("Display {i} {}", "\"".repeat(100)),
                    resolution: Resolution {
                        width: 1920,
                        height: 1080,
                    },
                    primary: (i == 0).then_some(true),
                    selectable: true,
                })
                .collect(),
            encoders: vec!["h264".into()],
            ..Default::default()
        };
        let mut offset = 0;
        let mut rows = Vec::new();
        loop {
            let frame = catalog_page(&caps, offset);
            assert!(frame.len() < LINE_LIMIT);
            let page: Value =
                serde_json::from_str(frame.strip_prefix("capture-catalog ").unwrap()).unwrap();
            assert_eq!(page["total"], 81);
            rows.extend(page["entries"].as_array().unwrap().iter().cloned());
            let Some(next) = page["next"].as_u64() else {
                break;
            };
            assert_eq!(next as usize, rows.len());
            assert!(next as usize > offset);
            offset = next as usize;
        }
        assert_eq!(rows.len(), 81);
        assert_eq!(rows[0]["primary"], true);
        assert_eq!(rows[79]["id"], "DP-79");
        assert_eq!(rows[80]["kind"], "encoder");
    }
}

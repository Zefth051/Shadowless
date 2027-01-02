//! Capture preferences, capabilities and the configuration accepted at launch.

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub min: u32,
    pub max: u32,
}

impl Range {
    pub fn contains(self, value: u32) -> bool {
        (self.min..=self.max).contains(&value)
    }

    pub fn clamp(self, value: u32) -> u32 {
        value.max(self.min).min(self.max)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub fn parse(text: &str) -> Option<Self> {
        let (width, height) = text.split_once('x')?;
        let (width, height) = (width.parse().ok()?, height.parse().ok()?);
        (width > 0 && height > 0).then_some(Self { width, height })
    }
}

impl std::fmt::Display for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor {
    pub id: String,
    pub name: String,
    pub resolution: Resolution,
    pub primary: Option<bool>,
    pub selectable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gpu {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsGpu {
    pub id: String,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsystem_id: u32,
    /// Session-local DXGI adapter LUID, for diagnostics.
    pub luid: String,
    pub kind: String,
    pub owns_displays: Vec<String>,
    pub selectable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureRestartRequired {
    pub gpu: bool,
    pub capture_method: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncoderDetails {
    pub id: String,
    pub codec: String,
    pub family: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsCaptureCapabilities {
    pub gpus: Vec<WindowsGpu>,
    pub capture_methods: Vec<String>,
    /// The running OBS source reported its method list. Before start this is a packaging check.
    pub capture_methods_verified: bool,
    pub restart_required: CaptureRestartRequired,
    pub render_adapter_id: Option<String>,
    pub render_adapter_luid: Option<String>,
    pub active_capture_method: Option<String>,
    /// Why Windows draws its border around the capture that runs now: `system` (this Windows cannot remove it) or
    /// `permission` (it did not allow it).
    pub border_reason: Option<String>,
    pub encoder_device: Option<String>,
    pub active_encoder: Option<String>,
    /// Unknown until OBS loads the encoder plugins with a render device.
    pub encoders: Option<Vec<EncoderDetails>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CaptureCapabilities {
    /// Concrete default, if the backend exposes one. "auto" always keeps the backend's default.
    pub default_source: Option<String>,
    pub monitor_capture_method: Option<String>,
    /// Source kinds, including "monitor" (catalog ids) and "window" (platform ids).
    pub sources: Vec<String>,
    pub monitors: Vec<Monitor>,
    pub gpus: Vec<Gpu>,
    pub encoders: Vec<String>,
    pub windows: Option<WindowsCaptureCapabilities>,
    /// Selectable values of the codec setting, separate from encoder identifiers.
    pub codecs: Vec<String>,
    pub containers: Vec<String>,
    pub fps: Option<Range>,
    pub fps_values: Vec<u32>,
    pub video_bitrate_kbps: Option<Range>,
    pub video_bitrate_step: u32,
    /// Inclusive per-axis dimension range for even resolutions.
    pub dimensions: Option<Range>,
    pub resolutions: Vec<Resolution>,
    pub replay_secs: Option<Range>,
    pub replay_secs_values: Vec<u32>,
    pub size_limit_mb: Vec<u32>,
    pub editable_output: bool,
    pub private_output: bool,
    pub recording: bool,
    pub pause: bool,
    pub combined: bool,
}

impl CaptureCapabilities {
    pub fn supports_source(&self, source: &str) -> bool {
        if let Some(id) = source.strip_prefix("monitor:") {
            return self.monitors.iter().any(|m| m.selectable && m.id == id);
        }
        if let Some(id) = source.strip_prefix("window:0x") {
            return self.sources.iter().any(|s| s == "window")
                && u32::from_str_radix(id, 16).is_ok_and(|id| id > 0);
        }
        self.sources
            .iter()
            .any(|s| s == source && s != "monitor" && s != "window")
    }

    pub fn supports_resolution(&self, size: Resolution) -> bool {
        self.resolutions.contains(&size)
            || self.dimensions.is_some_and(|range| {
                size.width % 2 == 0
                    && size.height % 2 == 0
                    && range.contains(size.width)
                    && range.contains(size.height)
            })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaptureConfig {
    pub audio: Option<crate::AudioConfig>,
    pub overlays: Option<crate::OverlayScene>,
    pub source: Option<String>,
    pub codec: Option<String>,
    pub container: Option<String>,
    pub fps: Option<u32>,
    pub video_bitrate_kbps: Option<u32>,
    pub resolution: Option<Resolution>,
    /// An explicit request for native size, independent of launch options.
    pub native_resolution: bool,
    pub replay_secs: Option<u32>,
    /// Replay buffer storage backend (`disk` | `ram`). `None` defaults to `disk` on Linux.
    pub replay_storage: Option<String>,
    pub size_limit_mb: Option<u32>,
    pub output_root: Option<PathBuf>,
    /// Windows recorder render GPU: a stable identity advertised in `WindowsCaptureCapabilities`. `None` = Automatic.
    pub gpu: Option<String>,
    /// Windows display capture method: `dxgi` or `wgc`. `None` = Automatic.
    pub capture_method: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveCapture {
    /// Backend-accepted launch configuration. An absent value has no confirmed readback.
    pub config: CaptureConfig,
    /// Fields whose explicit preferences were adjusted or could not be applied.
    pub adjusted: Vec<&'static str>,
}

/// Use the closest supported value. Ties choose the lower value.
pub fn resolve_value(value: u32, range: Range, choices: &[u32]) -> u32 {
    choices
        .iter()
        .copied()
        .min_by_key(|&choice| (value.abs_diff(choice), choice))
        .unwrap_or_else(|| range.clamp(value))
}

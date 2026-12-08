use super::{check_error, escape_setting, expect_ok, settings_reply, Client, Feed, Receiver};
use serde_json::Value;
use std::fmt::{self, Write};
use std::io::{self, ErrorKind};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureCapabilities {
    pub default_source: Option<String>,
    pub monitor_capture_method: Option<String>,
    pub sources: Vec<String>,
    pub codecs: Vec<String>,
    pub containers: Vec<String>,
    /// Inclusive minimum and maximum.
    pub fps: Option<[u32; 2]>,
    pub fps_values: Vec<u32>,
    pub video_bitrate_kbps: Option<[u32; 2]>,
    pub video_bitrate_step: u32,
    pub dimensions: Option<[u32; 2]>,
    pub resolutions: Vec<String>,
    pub replay_secs: Option<[u32; 2]>,
    pub replay_secs_values: Vec<u32>,
    pub size_limit_mb_values: Vec<u32>,
    pub editable_output: bool,
    pub private_output: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureCatalogEntry {
    Monitor {
        id: String,
        name: String,
        width: u32,
        height: u32,
        primary: Option<bool>,
        selectable: bool,
    },
    Gpu {
        id: String,
        name: String,
    },
    Encoder {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureCatalogPage {
    pub total: usize,
    pub next: Option<usize>,
    pub entries: Vec<CaptureCatalogEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureStorage {
    pub root: PathBuf,
    pub free_bytes: u64,
    pub used_bytes: u64,
    pub total_bytes: u64,
}

/// Active outputs and recording pause state, independent of saved preferences.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureState {
    pub replay_active: bool,
    pub recording_active: bool,
    pub paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveCapture {
    pub capture_source: Option<String>,
    pub codec: Option<String>,
    pub container: Option<String>,
    pub fps: Option<u32>,
    pub video_bitrate_kbps: Option<u32>,
    pub resolution: Option<String>,
    pub replay_secs: Option<u32>,
    pub size_limit_mb: Option<u32>,
    pub output_root: Option<PathBuf>,
    pub adjusted: Vec<String>,
}

/// A server-side apply failure, available through `io::Error::get_ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyError {
    pub code: String,
    pub key: String,
    pub message: String,
}

impl fmt::Display for ApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.key.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.key, self.message)
        }
    }
}

impl std::error::Error for ApplyError {}

impl Client {
    pub fn capture_state(&mut self) -> io::Result<CaptureState> {
        let value = reply_json(&self.request("capture-state")?, "capture-state ")?;
        decode(|| Some(CaptureState {
            replay_active: value["replay_active"].as_bool()?,
            recording_active: value["recording_active"].as_bool()?,
            paused: value["paused"].as_bool()?,
        }))
    }

    pub fn capture_capabilities(&mut self) -> io::Result<CaptureCapabilities> {
        let value = reply_json(&self.request("capture-caps")?, "capture-caps ")?;
        decode(|| {
            Some(CaptureCapabilities {
                default_source: optional(&value["default_source"], string)?,
                monitor_capture_method: optional(&value["monitor_capture_method"], string)?,
                sources: array(&value["sources"], string)?,
                codecs: array(&value["codecs"], string)?,
                containers: array(&value["containers"], string)?,
                fps: optional(&value["fps"], range)?,
                fps_values: array(&value["fps_values"], u32_value)?,
                video_bitrate_kbps: optional(&value["video_bitrate_kbps"], range)?,
                video_bitrate_step: u32_value(&value["video_bitrate_step"])?,
                dimensions: optional(&value["dimensions"], range)?,
                resolutions: array(&value["resolutions"], string)?,
                replay_secs: optional(&value["replay_secs"], range)?,
                replay_secs_values: array(&value["replay_secs_values"], u32_value)?,
                size_limit_mb_values: array(&value["size_limit_mb_values"], u32_value)?,
                editable_output: value["editable_output"].as_bool()?,
                private_output: value["private_output"].as_bool()?,
            })
        })
    }

    pub fn capture_catalog(&mut self, offset: usize) -> io::Result<CaptureCatalogPage> {
        let value = reply_json(
            &self.request(&format!("capture-catalog {offset}"))?,
            "capture-catalog ",
        )?;
        let number = |v: &Value| usize::try_from(v.as_u64()?).ok();
        decode(|| {
            Some(CaptureCatalogPage {
                total: number(&value["total"])?,
                next: optional(&value["next"], number)?,
                entries: array(&value["entries"], catalog_entry)?,
            })
        })
    }

    pub fn capture_storage(&mut self) -> io::Result<CaptureStorage> {
        let value = reply_json(&self.request("capture-storage")?, "capture-storage ")?;
        decode(|| {
            Some(CaptureStorage {
                root: value["root"].as_str()?.into(),
                free_bytes: value["free_bytes"].as_u64()?,
                used_bytes: value["used_bytes"].as_u64()?,
                total_bytes: value["total_bytes"].as_u64()?,
            })
        })
    }

    /// Read only explicit capture preferences. Absent keys use launch defaults.
    pub fn capture_settings(&mut self) -> io::Result<Vec<(String, String)>> {
        let reply = self.request("capture-settings")?;
        let mut fields = settings_reply(&reply, "capture-settings")?;
        for (key, value) in &mut fields {
            if matches!(key.as_str(), "output_root" | "capture_source") {
                *value = decode(|| super::unescape(value))?;
            }
        }
        Ok(fields)
    }

    /// Validate and save this batch atomically. Pass raw values, including paths with spaces.
    pub fn apply_capture(&mut self, fields: &[(&str, &str)]) -> io::Result<()> {
        let mut command = String::from("apply");
        for &(key, value) in fields {
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "invalid capture setting name",
                ));
            }
            write!(command, " {key}={}", escape_setting(value)).expect("writing to String");
        }
        apply_reply(self.request(&command)?, "err apply ")
    }

    pub fn effective_capture(&mut self) -> io::Result<Option<EffectiveCapture>> {
        effective(&reply_json(
            &self.request("capture-effective")?,
            "capture-effective ",
        )?)
    }

    /// Receive effective-state changes on a dedicated control connection. The stream
    /// begins with live updates. Get an initial snapshot with `effective_capture`.
    pub fn subscribe_capture(mut self) -> io::Result<Receiver<Option<EffectiveCapture>>> {
        if self.feed == Feed::Control {
            expect_ok(self.request("subscribe capture")?)?;
        }
        if self.feed != Feed::CaptureSubscribed {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Expected a capture subscription",
            ));
        }
        self.read_events(|frame, send| {
            let state = std::str::from_utf8(frame)
                .ok()
                .and_then(|line| reply_json(line, "event capture-effective ").ok())
                .and_then(|value| effective(&value).ok());
            state.is_some_and(|state| send.try_send(state).is_ok())
        })
    }
}

pub(super) fn apply_reply(reply: String, prefix: &str) -> io::Result<()> {
    if let Some(body) = reply.strip_prefix(prefix) {
        let value: Value = serde_json::from_str(body)
            .map_err(|error| io::Error::new(ErrorKind::InvalidData, error))?;
        let error = decode(|| Some(ApplyError {
            code: string(&value["code"])?,
            key: string(&value["key"])?,
            message: string(&value["message"])?,
        }))?;
        return Err(io::Error::other(error));
    }
    expect_ok(reply)
}

pub(super) fn reply_json(reply: &str, prefix: &str) -> io::Result<Value> {
    check_error(reply)?;
    let text = decode(|| reply.strip_prefix(prefix))?;
    serde_json::from_str(text).map_err(|error| io::Error::new(ErrorKind::InvalidData, error))
}

pub(super) fn decode<T>(parse: impl FnOnce() -> Option<T>) -> io::Result<T> {
    parse().ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core configuration reply"))
}

pub(super) fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

pub(super) fn u32_value(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok()
}

pub(super) fn range(value: &Value) -> Option<[u32; 2]> {
    let [min, max] = value.as_array()?.as_slice() else {
        return None;
    };
    Some([u32_value(min)?, u32_value(max)?])
}

pub(super) fn array<T>(value: &Value, parse: impl FnMut(&Value) -> Option<T>) -> Option<Vec<T>> {
    value.as_array()?.iter().map(parse).collect()
}

pub(super) fn optional<T>(value: &Value, parse: impl FnOnce(&Value) -> Option<T>) -> Option<Option<T>> {
    if value.is_null() {
        Some(None)
    } else {
        parse(value).map(Some)
    }
}

fn catalog_entry(value: &Value) -> Option<CaptureCatalogEntry> {
    use CaptureCatalogEntry::*;
    let id = string(&value["id"])?;
    match value["kind"].as_str()? {
        "monitor" => Some(Monitor {
            id,
            name: string(&value["name"])?,
            width: u32_value(&value["width"])?,
            height: u32_value(&value["height"])?,
            primary: optional(&value["primary"], Value::as_bool)?,
            selectable: value["selectable"].as_bool()?,
        }),
        "gpu" => Some(Gpu {
            id,
            name: string(&value["name"])?,
        }),
        "encoder" => Some(Encoder { id }),
        _ => None,
    }
}

fn effective(value: &Value) -> io::Result<Option<EffectiveCapture>> {
    decode(|| {
        optional(value, |value| {
            Some(EffectiveCapture {
                capture_source: optional(&value["capture_source"], string)?,
                codec: optional(&value["codec"], string)?,
                container: optional(&value["container"], string)?,
                fps: optional(&value["fps"], u32_value)?,
                video_bitrate_kbps: optional(&value["video_bitrate_kbps"], u32_value)?,
                resolution: optional(&value["resolution"], string)?,
                replay_secs: optional(&value["replay_secs"], u32_value)?,
                size_limit_mb: optional(&value["size_limit_mb"], u32_value)?,
                output_root: optional(&value["output_root"], |v| v.as_str().map(PathBuf::from))?,
                adjusted: array(&value["adjusted"], string)?,
            })
        })
    })
}

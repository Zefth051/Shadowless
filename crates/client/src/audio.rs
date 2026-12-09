use super::capture::{apply_reply, array, decode, optional, range, reply_json, string, u32_value};
use super::{escape_setting, expect_ok, settings_reply, Client, Feed, Receiver};
use serde_json::Value;
use std::fmt::Write;
use std::io::{self, ErrorKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCapabilities {
    pub max_tracks: Option<u8>,
    pub per_app: bool,
    /// `"supported"`, `"unconfirmed"` (old recorder, still attempted) or `"unsupported"`; `None` from an older Core.
    pub app_support: Option<String>,
    pub separate_mic: bool,
    pub first_free_system_slot: bool,
    pub process_audio_availability: Option<String>,
    pub endpoints: bool,
    pub applications: bool,
    pub catalog_changes: bool,
    pub meters: bool,
    pub live_levels: bool,
    pub live_devices: bool,
    pub codecs: Vec<String>,
    pub bitrate_kbps: Option<[u32; 2]>,
    pub automatic_bitrate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEntryKind {
    Output,
    Input,
    Application,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCatalogEntry {
    pub kind: AudioEntryKind,
    pub id: String,
    pub label: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioCatalogPage {
    pub entries: Vec<AudioCatalogEntry>,
    pub total: usize,
    pub next: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrack {
    pub number: u8,
    pub source: AudioTrackSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioTrackSource {
    System,
    Microphone,
    Application(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPlan {
    Mixed,
    Tracks(Vec<AudioTrack>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveAudio {
    pub plan: AudioPlan,
    pub system_audio: Option<bool>,
    pub mic: Option<bool>,
    pub isolate_apps: bool,
    pub output_device: Option<String>,
    pub input_device: Option<String>,
    pub system_gain: Option<u8>,
    pub system_mute: Option<bool>,
    pub mic_gain: Option<u8>,
    pub mic_mute: Option<bool>,
    pub mic_boost_db: Option<u8>,
    pub audio_codec: Option<String>,
    pub audio_bitrate_kbps: Option<u32>,
    pub fallback: Vec<String>,
    /// Configured application tracks the capture cannot record (kept in settings, never replaced by system audio).
    pub skipped_apps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioState {
    pub effective: Option<EffectiveAudio>,
    pub restart_required: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioMeter {
    pub kind: AudioEntryKind,
    pub id: String,
    /// Peak in thousandths of full scale.
    pub peak: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioEvent {
    Effective(Box<AudioState>),
    CatalogChanged,
    Meters(Vec<AudioMeter>),
}

impl Client {
    pub fn audio_capabilities(&mut self) -> io::Result<AudioCapabilities> {
        let v = reply_json(&self.request("audio-caps")?, "audio-caps ")?;
        decode(|| Some(AudioCapabilities {
            max_tracks: optional(&v["max_tracks"], u8_value)?,
            per_app: v["per_app"].as_bool()?,
            app_support: optional(&v["app_support"], string)?,
            separate_mic: v["separate_mic"].as_bool()?,
            first_free_system_slot: v["first_free_system_slot"].as_bool()?,
            process_audio_availability: optional(&v["process_audio_availability"], string)?,
            endpoints: v["endpoints"].as_bool()?,
            applications: v["applications"].as_bool()?,
            catalog_changes: v["catalog_changes"].as_bool()?,
            meters: v["meters"].as_bool()?,
            live_levels: v["live_levels"].as_bool()?,
            live_devices: v["live_devices"].as_bool()?,
            codecs: array(&v["codecs"], string)?,
            bitrate_kbps: optional(&v["bitrate_kbps"], range)?,
            automatic_bitrate: v["automatic_bitrate"].as_bool()?,
        }))
    }

    /// Start at zero and follow `next` on this connection.
    pub fn audio_catalog(&mut self, offset: usize) -> io::Result<AudioCatalogPage> {
        let v = reply_json(&self.request(&format!("audio-catalog {offset}"))?, "audio-catalog ")?;
        let number = |v: &Value| usize::try_from(v.as_u64()?).ok();
        decode(|| Some(AudioCatalogPage {
            total: number(&v["total"])?,
            next: optional(&v["next"], number)?,
            entries: array(&v["entries"], |row| Some(AudioCatalogEntry {
                kind: kind(&row["kind"])?,
                id: string(&row["id"])?,
                label: string(&row["label"])?,
                is_default: row["default"].as_bool()?,
            }))?,
        }))
    }

    /// The audio groups in force (stored, migrated from older routes, or the defaults).
    pub fn audio_groups(&mut self) -> io::Result<contracts::GroupSet> {
        let reply = self.request("audio-groups")?;
        let text = reply.strip_prefix("audio-groups ").ok_or_else(|| io::Error::new(ErrorKind::InvalidData, reply.clone()))?;
        contracts::group_wire::parse(text.trim())
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "no audio groups"))
    }

    /// Get explicit preferences in wire syntax, ready to use with the raw IPC.
    pub fn audio_settings(&mut self) -> io::Result<Vec<(String, String)>> {
        settings_reply(&self.request("audio-settings")?, "audio-settings")
    }

    /// Apply a batch. Pass raw endpoint IDs and ordinary scalar values.
    /// For audio_routes, app_audio and app_audio_disabled, escape each identity
    /// with `escape_setting` and leave the list delimiters literal.
    pub fn apply_audio(&mut self, fields: &[(&str, &str)]) -> io::Result<()> {
        let mut command = String::from("audio-apply");
        for &(key, value) in fields {
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                return Err(io::Error::new(ErrorKind::InvalidInput, "invalid audio setting name"));
            }
            let value = if matches!(key, "audio_routes" | "app_audio" | "app_audio_disabled") {
                if value.bytes().any(|b| b.is_ascii_whitespace()) {
                    return Err(io::Error::new(ErrorKind::InvalidInput, "escape identities before joining the list"));
                }
                value.to_owned()
            } else {
                escape_setting(value)
            };
            write!(command, " {key}={value}").expect("writing to String");
        }
        apply_reply(self.request(&command)?, "err audio-apply ")
    }

    pub fn effective_audio(&mut self) -> io::Result<AudioState> {
        let v = reply_json(&self.request("audio-effective")?, "audio-effective ")?;
        decode(|| state(&v))
    }

    /// Receive subsequent updates on a dedicated connection. Query
    /// `effective_audio` on the request connection for an initial snapshot.
    pub fn subscribe_audio(mut self) -> io::Result<Receiver<AudioEvent>> {
        if self.feed == Feed::Control {
            expect_ok(self.request("subscribe audio")?)?;
        }
        if self.feed != Feed::AudioSubscribed {
            return Err(io::Error::new(ErrorKind::InvalidInput, "expected an audio subscription"));
        }
        self.read_events(|frame, send| {
            let Some(event) = std::str::from_utf8(frame).ok().and_then(decode_event) else {
                return true;
            };
            let lossy = matches!(event, AudioEvent::Meters(ref meters) if !meters.is_empty());
            match send.try_send(event) {
                Ok(()) => true,
                Err(std::sync::mpsc::TrySendError::Full(_)) => lossy,
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
            }
        })
    }
}

fn decode_event(line: &str) -> Option<AudioEvent> {
    if line == "event audio-catalog-changed" {
        return Some(AudioEvent::CatalogChanged);
    }
    if let Some(body) = line.strip_prefix("event audio-effective ") {
        return Some(AudioEvent::Effective(Box::new(state(&serde_json::from_str(body).ok()?)?)));
    }
    let body = line.strip_prefix("event audio-meters ")?;
    Some(AudioEvent::Meters(array(&serde_json::from_str(body).ok()?, |row| {
        Some(AudioMeter {
            kind: kind(&row["kind"])?,
            id: string(&row["id"])?,
            peak: row["peak"].as_u64()?.min(1000) as u16,
        })
    })?))
}

fn state(v: &Value) -> Option<AudioState> {
    Some(AudioState {
        effective: optional(&v["effective"], effective)?,
        restart_required: array(&v["restart_required"], string)?,
    })
}

fn effective(v: &Value) -> Option<EffectiveAudio> {
    let plan = match v["mode"].as_str()? {
        "mixed" => AudioPlan::Mixed,
        "tracks" => AudioPlan::Tracks(array(&v["tracks"], track)?),
        _ => return None,
    };
    Some(EffectiveAudio {
        plan,
        system_audio: optional(&v["system_audio"], Value::as_bool)?,
        mic: optional(&v["mic"], Value::as_bool)?,
        isolate_apps: v["isolate_apps"].as_bool()?,
        output_device: optional(&v["output_device"], string)?,
        input_device: optional(&v["input_device"], string)?,
        system_gain: optional(&v["system_gain"], u8_value)?,
        system_mute: optional(&v["system_mute"], Value::as_bool)?,
        mic_gain: optional(&v["mic_gain"], u8_value)?,
        mic_mute: optional(&v["mic_mute"], Value::as_bool)?,
        mic_boost_db: optional(&v["mic_boost_db"], u8_value)?,
        audio_codec: optional(&v["audio_codec"], string)?,
        audio_bitrate_kbps: optional(&v["audio_bitrate_kbps"], u32_value)?,
        fallback: array(&v["fallback"], string)?,
        skipped_apps: if v["skipped_apps"].is_null() { Vec::new() } else { array(&v["skipped_apps"], string)? },
    })
}

fn track(v: &Value) -> Option<AudioTrack> {
    let source = match v["role"].as_str()? {
        "system" => AudioTrackSource::System,
        "microphone" => AudioTrackSource::Microphone,
        "application" => AudioTrackSource::Application(string(&v["id"])?),
        _ => return None,
    };
    Some(AudioTrack { number: u8_value(&v["number"])?, source })
}

fn kind(value: &Value) -> Option<AudioEntryKind> {
    match value.as_str()? {
        "output" => Some(AudioEntryKind::Output),
        "input" => Some(AudioEntryKind::Input),
        "application" => Some(AudioEntryKind::Application),
        _ => None,
    }
}

fn u8_value(v: &Value) -> Option<u8> {
    u8::try_from(v.as_u64()?).ok()
}

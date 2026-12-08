use crate::{check_error, escape, unescape, Client, Marker, MarkerFormat};
use serde_json::Value;
use std::io::{self, ErrorKind};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub struct MarkerAdded {
    pub path: PathBuf,
    pub t: f64,
    pub label: String,
    /// Zero-based index in the recording journal.
    pub index: usize,
}

impl MarkerAdded {
    pub(crate) fn decode(json: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(json).ok()?;
        Some(Self {
            path: value["path"].as_str()?.into(),
            t: value["t"].as_f64().filter(|&t| t.is_finite() && t >= 0.0)?,
            label: value["label"].as_str()?.into(),
            index: value["index"].as_u64()?.try_into().ok()?,
        })
    }
}

impl Client {
    /// Add a marker to the active recording. An omitted label is stored as an empty string.
    pub fn marker(&mut self, label: Option<&str>) -> io::Result<MarkerAdded> {
        let command = label.map_or_else(|| "marker".into(), |label| format!("marker {label}"));
        let reply = self.request(&command)?;
        check_error(&reply)?;
        reply
            .strip_prefix("marker ")
            .and_then(MarkerAdded::decode)
            .ok_or_else(invalid_reply)
    }

    /// Read markers in order using a library name or an absolute path inside the library.
    pub fn markers(&mut self, path: &str) -> io::Result<Vec<Marker>> {
        let path = escape(path);
        let mut markers = Vec::new();
        loop {
            let reply = self.request(&format!("markers {path} {}", markers.len()))?;
            check_error(&reply)?;
            let value: Value =
                serde_json::from_str(reply.strip_prefix("markers ").ok_or_else(invalid_reply)?)
                    .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
            let page: Vec<Marker> = serde_json::from_value(value["markers"].clone())
                .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
            let count = page.len();
            markers.extend(page);
            match value.get("next") {
                Some(Value::Null) => return Ok(markers),
                Some(next) if count != 0 && next.as_u64() == Some(markers.len() as u64) => {}
                _ => return Err(invalid_reply()),
            }
        }
    }

    /// Export to a sibling file and return its decoded library-relative name.
    pub fn export_markers(&mut self, path: &str, format: MarkerFormat) -> io::Result<String> {
        let reply = self.request(&format!(
            "export-markers {} {}",
            escape(path),
            format.extension()
        ))?;
        check_error(&reply)?;
        reply
            .strip_prefix("ok ")
            .and_then(unescape)
            .ok_or_else(invalid_reply)
    }
}

fn invalid_reply() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "Invalid Core marker reply")
}

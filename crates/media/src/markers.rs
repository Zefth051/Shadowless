//! Crash journal for a recording. Finalized markers live in container chapters.

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const MAX_MARKER_LABEL_BYTES: usize = 512;

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    /// Seconds on the file's playback timeline.
    pub t: f64,
    pub label: String,
}

#[derive(Deserialize)]
struct Sidecar<T> {
    version: u32,
    markers: T,
}

pub fn marker_sidecar_path(media: &Path) -> PathBuf {
    let mut path = media.as_os_str().to_owned();
    path.push(".markers.json");
    path.into()
}

/// Read complete journal records and the original version-1 sidecar format.
pub fn read_markers(media: &Path) -> Vec<Marker> {
    let sidecar = marker_sidecar_path(media);
    let read = || -> Option<Vec<Marker>> {
        let meta = fs::symlink_metadata(&sidecar).ok()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        BufReader::new(File::open(sidecar).ok()?)
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if let Ok(data) = serde_json::from_slice::<Sidecar<Vec<Marker>>>(&bytes) {
            return (data.version == VERSION && data.markers.iter().all(valid))
                .then_some(data.markers);
        }
        Some(
            bytes
                .split_inclusive(|&b| b == b'\n')
                .filter(|line| line.ends_with(b"\n"))
                .filter_map(|line| serde_json::from_slice::<Marker>(line).ok())
                .filter(valid)
                .collect(),
        )
    };
    read().unwrap_or_default()
}

/// Append one marker and flush journal data. The caller serializes edits to each journal.
pub fn append_marker(media: &Path, marker: &Marker) -> io::Result<()> {
    let mut bytes = encode_record(marker)?;
    let sidecar = marker_sidecar_path(media);
    // A supported version-1 journal is one JSON document: appending a JSONL row would make it unreadable.
    // Migrate it atomically to rows first.
    if let Ok(meta) = fs::symlink_metadata(&sidecar) {
        if meta.is_file() && meta.len() <= MAX_BYTES {
            if let Ok(old) = fs::read(&sidecar) {
                if serde_json::from_slice::<Sidecar<Vec<Marker>>>(&old).is_ok_and(|d| d.version == VERSION) {
                    let mut rows = read_markers(media);
                    rows.push(marker.clone());
                    return write_markers(media, &rows);
                }
            }
        }
    }
    let created = match fs::symlink_metadata(&sidecar) {
        Ok(meta) if !meta.is_file() => return Err(io::Error::other("Invalid marker journal")),
        Ok(_) => false,
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(e) => return Err(e),
    };
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&sidecar)?;
    let len = file.metadata()?.len();
    if len > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != [b'\n'] {
            bytes.insert(0, b'\n'); // Finish the interrupted line without rewriting history.
        }
    }
    if len + bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::other("Marker journal exceeds the size limit"));
    }
    file.write_all(&bytes)?;
    file.sync_data()?;
    if cfg!(unix) && created {
        let parent = sidecar
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Replace a journal with a complete set of rows.
pub fn write_markers(media: &Path, markers: &[Marker]) -> io::Result<()> {
    let sidecar = marker_sidecar_path(media);
    let parent = sidecar
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    let mut len = 0;
    for marker in markers {
        let bytes = encode_record(marker)?;
        len += bytes.len() as u64;
        if len > MAX_BYTES {
            return Err(io::Error::other("Marker journal exceeds the size limit"));
        }
        temp.write_all(&bytes)?;
    }
    temp.as_file().sync_all()?;
    temp.persist(sidecar).map_err(|err| err.error)?;
    Ok(())
}

fn encode_record(marker: &Marker) -> io::Result<Vec<u8>> {
    if !valid(marker) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid marker timestamp or label",
        ));
    }
    let mut bytes = serde_json::to_vec(marker)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub(crate) fn valid(marker: &Marker) -> bool {
    marker.t.is_finite() && marker.t >= 0.0 && marker.label.len() <= MAX_MARKER_LABEL_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appending_keeps_jsonl_rows_and_isolates_a_torn_write() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("Recording.mkv");
        let marker = Marker {
            t: 0.417,
            label: "Highlight".into(),
        };
        let journal = marker_sidecar_path(&media);
        append_marker(&media, &marker).unwrap();
        append_marker(&media, &marker).unwrap();
        let clean = fs::read_to_string(&journal).unwrap();
        assert_eq!(clean.lines().count(), 2);
        assert!(clean
            .lines()
            .all(|line| serde_json::from_str::<Marker>(line).is_ok()));
        OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap()
            .write_all(b"{\"t\":")
            .unwrap();
        append_marker(&media, &marker).unwrap();
        assert_eq!(read_markers(&media), vec![marker; 3]);
        assert!(fs::read_to_string(&journal).unwrap().starts_with(&clean));
    }

    #[test]
    fn reads_only_valid_versioned_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("Recording.mkv");
        let sidecar = marker_sidecar_path(&media);
        assert_eq!(sidecar, dir.path().join("Recording.mkv.markers.json"));
        assert!(read_markers(&media).is_empty());
        for contents in [
            "truncated",
            r#"{"version":2,"markers":[{"t":1,"label":"x"}]}"#,
            r#"{"version":1,"markers":[{"t":-1,"label":"x"}]}"#,
        ] {
            fs::write(&sidecar, contents).unwrap();
            assert!(read_markers(&media).is_empty());
        }
        fs::write(
            &sidecar,
            r#"{"version":1,"markers":[{"t":0.417,"label":"Legacy"}]}"#,
        )
        .unwrap();
        assert_eq!(
            read_markers(&media),
            [Marker {
                t: 0.417,
                label: "Legacy".into()
            }]
        );
        let markers = vec![Marker {
            t: 1.25,
            label: "Example\n🔥".into(),
        }];
        write_markers(&media, &markers).unwrap();
        assert_eq!(read_markers(&media), markers);
        let invalid = [Marker {
            t: f64::NAN,
            label: "invalid".into(),
        }];
        assert!(write_markers(&media, &invalid).is_err());
        assert_eq!(read_markers(&media), markers);
        write_markers(&media, &[]).unwrap();
        assert!(read_markers(&media).is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[derive(Clone, Copy, Debug)]
pub enum MarkerFormat {
    Json,
    Csv,
    Edl,
}

impl MarkerFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Csv => "csv",
            Self::Edl => "edl",
        }
    }
}

impl std::str::FromStr for MarkerFormat {
    type Err = io::Error;

    fn from_str(token: &str) -> io::Result<Self> {
        match token {
            "json" => Ok(Self::Json),
            "csv" => Ok(Self::Csv),
            "edl" => Ok(Self::Edl),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected json, csv or edl",
            )),
        }
    }
}

impl crate::MediaService {
    /// Export marker rows to a sibling file. An existing export is never overwritten.
    pub fn export_markers(
        &self,
        source: &Path,
        rows: &[Marker],
        format: MarkerFormat,
        cancel: &crate::CancellationToken,
    ) -> Result<PathBuf, crate::MediaError> {
        let (source, container) = self.resolve(source)?;
        let parent = source.parent().expect("resolved file with parent");
        let mut output = tempfile::NamedTempFile::new_in(parent)?;
        match format {
            MarkerFormat::Json => {
                serde_json::to_writer_pretty(&mut output, rows).map_err(io::Error::other)?;
                writeln!(output)?;
            }
            MarkerFormat::Csv => {
                write!(output, "t,label\r\n")?;
                for row in rows {
                    // Spreadsheet formula injection: labels starting with = + - @ (or control whitespace) get a leading '.
                    let label = if row.label.starts_with(['=', '+', '-', '@', '\t', '\r']) {
                        format!("'{}", row.label)
                    } else {
                        row.label.clone()
                    };
                    write!(output, "{},\"{}\"\r\n", row.t, label.replace('"', "\"\""))?;
                }
            }
            MarkerFormat::Edl => {
                let info = self.probe_clip(&source, container, cancel)?;
                let rate = info
                    .streams
                    .iter()
                    .find(|v| v.kind == crate::StreamKind::Video && !v.is_attached_picture())
                    .and_then(|v| v.avg_frame_rate.as_deref())
                    .and_then(|rate| {
                        let (n, d) = rate.split_once('/')?;
                        let actual = n.parse::<f64>().ok()? / d.parse::<f64>().ok()?;
                        (actual.is_finite() && (1.0..=120.0).contains(&actual)).then_some(actual)
                    })
                    .ok_or(crate::MediaError::InvalidSource(
                        "EDL requires a known video frame rate",
                    ))?;
                write!(output, "TITLE: Shadowless markers\nFCM: NON-DROP FRAME\n\n")?;
                let fps = rate.round() as u64;
                let tc = |frame: u64| {
                    format!(
                        "{:02}:{:02}:{:02}:{:02}",
                        frame / fps / 3600,
                        frame / fps / 60 % 60,
                        frame / fps % 60,
                        frame % fps
                    )
                };
                for (i, row) in rows.iter().enumerate() {
                    let frame = (row.t * rate).round() as u64;
                    let start = tc(frame);
                    let end = tc(frame.saturating_add(1));
                    let label = row.label.replace(['\r', '\n', '|', '\0'], " ");
                    writeln!(output, "{:03}  001      V     C        {start} {end} {start} {end}\n |C:ResolveColorBlue |M:{label} |D:1\n", i + 1)?;
                }
            }
        }
        let name = source.file_name().expect("resolved file with name");
        let name = if name.len() <= 200 {
            name
        } else {
            std::ffi::OsStr::new("recording")
        };
        let export = parent
            .join(name)
            .with_added_extension(format!("markers-export.{}", format.extension()));
        cancel.check()?;
        let mut output = output.into_temp_path();
        for number in 1.. {
            let path = if number == 1 {
                export.clone()
            } else {
                export.with_extension(format!("{number}.{}", format.extension()))
            };
            match output.persist_noclobber(&path) {
                Ok(()) => return Ok(path),
                Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => output = err.path,
                Err(err) => return Err(err.error.into()),
            }
        }
        unreachable!()
    }
}

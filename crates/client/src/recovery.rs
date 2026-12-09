use crate::{check_error, escape, expect_ok, Client};
use std::io::{self, ErrorKind};
use std::path::Path;

pub use shadowless_media::recovery::{
    InsufficientSpace, RecoveryEntry, RecoveryPage, RecoveryUsage, Retention,
};

/// What the history panel shows next to a version.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct RecoveryPreview {
    pub id: String,
    pub duration_ms: u64,
    pub thumb: std::path::PathBuf,
}

impl Client {
    /// Get a page of versions, newest first. Pass zero to start at the newest.
    pub fn recovery_list(&mut self, offset: usize) -> io::Result<RecoveryPage> {
        self.recovery_json(&format!("recovery list {offset}"))
    }

    /// Move a version back to its original path, or save an independent copy.
    pub fn recovery_restore(&mut self, version_id: &str, as_copy: Option<&Path>) -> io::Result<()> {
        let mut command = format!("recovery restore {}", escape(version_id));
        if let Some(path) = as_copy {
            let path = path.to_str().ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidInput, "Copy path must be UTF-8")
            })?;
            command.push_str(" --as-copy ");
            command.push_str(&escape(path));
        }
        expect_ok(self.request(&command)?)
    }

    /// Duration and cached picture of a stored version (read-only; Core generates the picture on demand).
    pub fn recovery_preview(&mut self, version_id: &str) -> io::Result<RecoveryPreview> {
        self.recovery_json(&format!("recovery preview {}", escape(version_id)))
    }

    pub fn recovery_delete(&mut self, version_id: &str) -> io::Result<()> {
        expect_ok(self.request(&format!("recovery delete {}", escape(version_id)))?)
    }

    pub fn recovery_usage(&mut self) -> io::Result<RecoveryUsage> {
        self.recovery_json("recovery usage")
    }

    pub fn recovery_empty(&mut self, confirmation: &str) -> io::Result<()> {
        if confirmation != "confirm=EMPTY" {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "Emptying recovery requires confirm=EMPTY",
            ));
        }
        expect_ok(self.request("recovery empty confirm=EMPTY")?)
    }

    pub fn recovery_sweep(&mut self) -> io::Result<usize> {
        self.recovery_json("recovery sweep")
    }

    pub fn set_recovery_retention(&mut self, retention: Retention) -> io::Result<()> {
        self.set_setting("recovery_retention", retention.as_str())
    }

    fn recovery_json<T: serde::de::DeserializeOwned>(&mut self, command: &str) -> io::Result<T> {
        let reply = self.request(command)?;
        check_error(&reply)?;
        reply
            .strip_prefix("recovery ")
            .and_then(|json| serde_json::from_str(json).ok())
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Invalid Core recovery reply"))
    }
}

pub(crate) fn space_error(reason: &str) -> Option<InsufficientSpace> {
    let (needed, available) = reason
        .strip_prefix("insufficient-space needed=")?
        .split_once(" available=")?;
    Some(InsufficientSpace {
        needed: needed.parse().ok()?,
        available: available.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_changed_is_recognized_without_changing_the_control_enum() {
        assert!(crate::CoreEvent::Other("event recovery-changed".into()).is_recovery_changed());
        assert!(!crate::CoreEvent::LibraryChanged.is_recovery_changed());
    }

    #[test]
    fn space_error_survives_the_io_result_boundary() {
        let error =
            check_error("err insufficient-space needed=1048576 available=1024").unwrap_err();
        assert_eq!(
            error.get_ref().unwrap().downcast_ref::<InsufficientSpace>(),
            Some(&InsufficientSpace {
                needed: 1_048_576,
                available: 1024
            })
        );
        assert!(space_error("insufficient-space needed=bad available=0").is_none());
    }
}

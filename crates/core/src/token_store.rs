#[cfg(unix)]
mod unix;

#[cfg(unix)]
pub(crate) use unix::PortalSession;
#[cfg(unix)]
pub use unix::RestoreTokenStore;

#[cfg(not(unix))]
use crate::private_fs::private_directory_unavailable;
#[cfg(not(unix))]
use std::{io, path::Path};

/// The per-user portal token store requires a platform private directory.
#[cfg(not(unix))]
pub struct RestoreTokenStore {
    _private: (),
}

#[cfg(not(unix))]
impl RestoreTokenStore {
    pub fn open(_directory: impl AsRef<Path>) -> io::Result<Self> {
        Err(private_directory_unavailable())
    }

    pub fn load(&self) -> io::Result<Option<String>> {
        Err(private_directory_unavailable())
    }

    pub fn save(&self, _token: &str) -> io::Result<()> {
        Err(private_directory_unavailable())
    }

    pub fn adopt_from_gsr(&self, _path: &Path) -> io::Result<bool> {
        Err(private_directory_unavailable())
    }
}

#[cfg(any(unix, test))]
const MAX_TOKEN_LEN: usize = 256;

#[cfg(any(unix, test))]
fn valid(token: &str) -> bool {
    (8..=MAX_TOKEN_LEN).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::{valid, MAX_TOKEN_LEN};

    #[test]
    fn token_requires_eight_to_256_ascii_token_characters() {
        assert!(valid("Ab0_-xyz"));
        assert!(valid(&"a".repeat(MAX_TOKEN_LEN)));
        for token in [
            "abcdefg",
            "bad token",
            "bad/token",
            "valid-token\nsecond-token",
            "töken123",
            &"a".repeat(MAX_TOKEN_LEN + 1),
        ] {
            assert!(!valid(token), "{token:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn private_storage_is_unsupported() {
        let error = super::RestoreTokenStore::open("tokens")
            .err()
            .expect("expected an unsupported token store");
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }
}

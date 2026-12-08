#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(crate) use unix::PortalSession;
#[cfg(unix)]
pub use unix::RestoreTokenStore;
#[cfg(windows)]
pub use windows::RestoreTokenStore;

#[cfg(not(any(unix, windows)))]
use crate::private_fs::private_directory_unavailable;
#[cfg(not(any(unix, windows)))]
use std::{io, path::Path};

/// The per-user portal token store requires a platform private directory.
#[cfg(not(any(unix, windows)))]
pub struct RestoreTokenStore {
    _private: (),
}

#[cfg(not(any(unix, windows)))]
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

#[cfg(any(unix, windows, test))]
const MAX_TOKEN_LEN: usize = 256;

#[cfg(any(unix, windows, test))]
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
}

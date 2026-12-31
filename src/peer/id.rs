use std::{fmt, ops::Deref, sync::LazyLock};

use rand::{RngCore, rng};
use serde::Deserialize;

/// Process-wide `BitTorrent` peer ID (`-OREKOO-` + 12 random bytes).
pub static PEER_ID: LazyLock<Id> = LazyLock::new(Id::new);

/// 20-byte `BitTorrent` peer identifier.
#[derive(Deserialize, Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct Id([u8; 20]);

impl Id {
    /// Generates a new peer ID prefixed with `-OREKOO-`.
    #[must_use]
    pub fn generate() -> Self {
        Self::new()
    }

    /// Generates a new peer ID prefixed with `-OREKOO-`.
    fn new() -> Self {
        let mut byte_array: [u8; 20] = [0; 20];

        byte_array[..8].copy_from_slice(b"-OREKOO-");
        rng().fill_bytes(&mut byte_array[8..]);

        Self(byte_array)
    }

    /// Returns the raw 20-byte peer ID array.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    /// Percent-encodes all 20 bytes for tracker query strings.
    #[must_use]
    pub fn url_encoded(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(60);
        for x in &self.0 {
            let _ = write!(out, "%{x:02X}");
        }
        out
    }

    /// Formats a compact human-readable label (ASCII prefix if printable, else hex).
    #[must_use]
    pub fn display_prefix(&self) -> String {
        let prefix = &self.0[..8];
        if prefix.iter().all(u8::is_ascii_graphic) {
            String::from_utf8_lossy(prefix).into_owned()
        } else {
            use std::fmt::Write as _;
            let mut out = String::with_capacity(16);
            for b in prefix {
                let _ = write!(out, "{b:02x}");
            }
            out
        }
    }
}

impl From<[u8; 20]> for Id {
    fn from(value: [u8; 20]) -> Self {
        Self(value)
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_prefix())
    }
}

impl Deref for Id {
    type Target = [u8];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

//! Error type shared by the bench-hub library.

use std::fmt;
use std::io;

/// Result alias used throughout bench-hub.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong in bench-hub.
#[derive(Debug)]
pub enum Error {
    /// Filesystem failure.
    Io(io::Error),
    /// JSON parse or serialize failure.
    Json(serde_json::Error),
    /// An estate.data envelope was malformed, had the wrong kind, or a newer version.
    Envelope(String),
    /// Benchmark output could not be interpreted.
    Ingest(String),
    /// Two records could not be compared.
    Compare(String),
    /// Profile artifact metadata was invalid or a stored blob was corrupt.
    Profile(String),
    /// A load plan or response record was invalid.
    Load(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io: {e}"),
            Self::Json(e) => write!(f, "json: {e}"),
            Self::Envelope(msg) => write!(f, "envelope: {msg}"),
            Self::Ingest(msg) => write!(f, "ingest: {msg}"),
            Self::Compare(msg) => write!(f, "compare: {msg}"),
            Self::Profile(msg) => write!(f, "profile: {msg}"),
            Self::Load(msg) => write!(f, "load: {msg}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Json(e) => Some(e),
            Self::Envelope(_)
            | Self::Ingest(_)
            | Self::Compare(_)
            | Self::Profile(_)
            | Self::Load(_) => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

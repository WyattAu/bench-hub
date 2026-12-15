//! estate.data v1 envelope: the mandatory shape for persisted state.
//!
//! `{"fmt":"estate.data","ver":1,"kind":"<crate>.<purpose>","updated_at":"RFC3339","data":{…}}`
//!
//! Loading validates `fmt`, the payload version and the `kind` (a file of one
//! kind is never loaded as another). Writing is atomic: serialize to a
//! temporary file in the target directory, fsync, then rename over the
//! destination.

use std::fs;
use std::io::Write as _;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Envelope format marker.
pub const FORMAT: &str = "estate.data";
/// Envelope schema version understood by this crate.
pub const VERSION: u32 = 1;

/// The estate.data envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Envelope<T> {
    /// Always [`FORMAT`].
    pub fmt: String,
    /// Payload schema version.
    pub ver: u32,
    /// Namespaced payload identifier, e.g. `bench-hub.result`.
    pub kind: String,
    /// RFC 3339 UTC timestamp of the last update.
    pub updated_at: String,
    /// The payload.
    pub data: T,
}

impl<T: Serialize> Envelope<T> {
    /// Wrap `data` in an envelope of the given `kind`.
    #[must_use]
    pub fn new(kind: &str, updated_at: String, data: T) -> Self {
        Self {
            fmt: FORMAT.to_string(),
            ver: VERSION,
            kind: kind.to_string(),
            updated_at,
            data,
        }
    }

    /// Serialize and write atomically (tmp file + rename) to `path`.
    pub fn write_atomic(&self, path: &Path) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        write_bytes_atomic(path, &bytes)
    }

    /// Serialize with sorted object keys and write atomically to `path`.
    ///
    /// `serde_json` maps keep their keys sorted, so equal payloads produce
    /// equal bytes. Use this when the stored file must be deterministic.
    pub fn write_atomic_sorted(&self, path: &Path) -> Result<()> {
        let value = serde_json::to_value(self)?;
        let mut bytes = serde_json::to_vec_pretty(&value)?;
        bytes.push(b'\n');
        write_bytes_atomic(path, &bytes)
    }
}

/// Write `bytes` verbatim and atomically (tmp file in the target directory,
/// fsync, rename over the destination).
pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let written = (|| -> Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

impl<T: DeserializeOwned> Envelope<T> {
    /// Read and validate an envelope, accepting only `expected_kind`.
    pub fn read(path: &Path, expected_kind: &str) -> Result<Self> {
        let bytes = fs::read(path)?;
        let envelope: Self = serde_json::from_slice(&bytes)?;
        if envelope.fmt != FORMAT {
            return Err(Error::Envelope(format!(
                "{}: fmt is '{}', expected '{FORMAT}'",
                path.display(),
                envelope.fmt
            )));
        }
        if envelope.ver > VERSION {
            return Err(Error::Envelope(format!(
                "{}: version {} is newer than supported {VERSION}",
                path.display(),
                envelope.ver
            )));
        }
        if envelope.kind != expected_kind {
            return Err(Error::Envelope(format!(
                "{}: kind is '{}', expected '{expected_kind}'",
                path.display(),
                envelope.kind
            )));
        }
        Ok(envelope)
    }
}

#[cfg(test)]
mod tests {
    use super::{Envelope, Error};
    use crate::model::{BenchResult, ResultRecord, Source};
    use crate::test_support::TempDir;

    fn record() -> ResultRecord {
        ResultRecord::new(
            "WyattAu/demo",
            "abc123",
            vec![BenchResult {
                repo: "WyattAu/demo".to_string(),
                commit: "abc123".to_string(),
                bench: "group/bench".to_string(),
                metric: "wall_time".to_string(),
                value: 1000.0,
                unit: "ns".to_string(),
                source: Source::Criterion,
            }],
        )
    }

    #[test]
    fn roundtrip() {
        let dir = TempDir::new("envelope");
        let path = dir.path().join("record.json");
        let envelope = Envelope::new(
            "bench-hub.result",
            "2026-12-13T00:00:00Z".to_string(),
            record(),
        );
        envelope.write_atomic(&path).unwrap();
        let loaded = Envelope::<ResultRecord>::read(&path, "bench-hub.result").unwrap();
        assert_eq!(loaded, envelope);
        // Atomic write leaves exactly the destination file behind.
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn rejects_wrong_kind() {
        let dir = TempDir::new("envelope-kind");
        let path = dir.path().join("record.json");
        Envelope::new("bench-hub.result", "t".to_string(), record())
            .write_atomic(&path)
            .unwrap();
        let error = Envelope::<ResultRecord>::read(&path, "other.kind").unwrap_err();
        assert!(matches!(error, Error::Envelope(_)));
        assert!(error.to_string().contains("kind"));
    }

    #[test]
    fn rejects_newer_version() {
        let dir = TempDir::new("envelope-version");
        let path = dir.path().join("record.json");
        let mut envelope = Envelope::new("bench-hub.result", "t".to_string(), record());
        envelope.ver = 2;
        envelope.write_atomic(&path).unwrap();
        let error = Envelope::<ResultRecord>::read(&path, "bench-hub.result").unwrap_err();
        assert!(matches!(error, Error::Envelope(_)));
        assert!(error.to_string().contains("newer"));
    }

    #[test]
    fn rejects_wrong_format() {
        let dir = TempDir::new("envelope-fmt");
        let path = dir.path().join("record.json");
        let mut envelope = Envelope::new("bench-hub.result", "t".to_string(), record());
        envelope.fmt = "other.data".to_string();
        envelope.write_atomic(&path).unwrap();
        let error = Envelope::<ResultRecord>::read(&path, "bench-hub.result").unwrap_err();
        assert!(matches!(error, Error::Envelope(_)));
        assert!(error.to_string().contains("fmt"));
    }
}

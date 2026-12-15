//! Content-addressed profile artifact store.
//!
//! Raw profiler output (samply, perf, iai) is stored once per content hash
//! under `<results-dir>/profiles/blobs/<sha256>`, next to an estate.data
//! metadata record (`kind` [`PROFILE_KIND`]) at
//! `<results-dir>/profiles/<repo>/<commit>/<sha256>.json`.
//!
//! Every metadata record carries the fields the profiling standard requires:
//! tool, tool version when reported, command line, commit, binary hash,
//! workload description, artifact size and storage time.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::envelope::{self, Envelope};
use crate::error::{Error, Result};
use crate::time;

/// Envelope `kind` for a stored profile artifact metadata record.
pub const PROFILE_KIND: &str = "bench-hub.profile";

/// Profiling tools accepted by [`ProfileMeta::validate`].
const TOOLS: [&str; 3] = ["samply", "perf", "iai"];

/// Caller-supplied metadata for [`store_profile`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileMeta {
    /// Profiling tool that produced the artifact (one of `samply`, `perf`, `iai`).
    pub tool: String,
    /// Tool version, when reported.
    pub version: Option<String>,
    /// Command line that produced the artifact, when recorded.
    pub command: Option<String>,
    /// Commit the profile was taken at.
    pub commit: String,
    /// SHA-256 of the profiled binary.
    pub binary_hash: String,
    /// Workload description.
    pub workload: String,
}

impl ProfileMeta {
    /// Validate required metadata and hash formats.
    ///
    /// Every missing field is named in the error, so one call reports all of
    /// them instead of one at a time.
    pub fn validate(&self) -> Result<()> {
        let mut missing = Vec::new();
        if self.tool.trim().is_empty() {
            missing.push("--tool");
        }
        if self.commit.trim().is_empty() {
            missing.push("--commit");
        }
        if self.binary_hash.trim().is_empty() {
            missing.push("--binary-hash");
        }
        if self.workload.trim().is_empty() {
            missing.push("--workload");
        }
        if !missing.is_empty() {
            return Err(Error::Profile(format!(
                "missing required metadata: {}",
                missing.join(", ")
            )));
        }
        if !TOOLS.contains(&self.tool.as_str()) {
            return Err(Error::Profile(format!(
                "--tool '{}' must be one of {}",
                self.tool,
                TOOLS.join(", ")
            )));
        }
        validate_commit(&self.commit)?;
        if !is_sha256_hex(&self.binary_hash) {
            return Err(Error::Profile(format!(
                "--binary-hash must be a 64-character hex SHA-256, got '{}'",
                self.binary_hash
            )));
        }
        Ok(())
    }
}

/// Metadata payload stored for one profile artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRecord {
    /// Content hash (SHA-256) of the artifact; also the blob file name.
    pub sha256: String,
    /// Profiling tool: `samply`, `perf` or `iai`.
    pub tool: String,
    /// Tool version, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Command line that produced the artifact, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Commit the profile was taken at.
    pub commit: String,
    /// SHA-256 of the profiled binary.
    pub binary_hash: String,
    /// Workload description.
    pub workload: String,
    /// Artifact size in bytes.
    pub size: u64,
    /// RFC 3339 UTC time the metadata was recorded.
    pub stored_at: String,
}

/// Result of [`store_profile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreOutcome {
    /// Content hash of the artifact.
    pub sha256: String,
    /// Content-addressed blob path.
    pub blob_path: PathBuf,
    /// Metadata envelope path.
    pub metadata_path: PathBuf,
    /// Whether the blob was written (false when it already existed).
    pub blob_stored: bool,
}

/// SHA-256 of `bytes` as lowercase hex.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in &digest {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

/// Whether `value` is a 64-character hexadecimal SHA-256.
#[must_use]
pub fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Store `artifact` content-addressed and write its metadata record.
///
/// Storing the same bytes twice is a no-op for the blob; the metadata record
/// is rewritten with the current `stored_at`. An existing blob whose content
/// no longer matches its name is an error, never silently reused.
pub fn store_profile(
    results_dir: &Path,
    repo: &str,
    meta: &ProfileMeta,
    artifact: &[u8],
) -> Result<StoreOutcome> {
    if repo.trim().is_empty() {
        return Err(Error::Profile(
            "missing required metadata: --repo".to_string(),
        ));
    }
    meta.validate()?;
    let sha256 = sha256_hex(artifact);
    let blob_path = blob_path(results_dir, &sha256);
    let blob_stored = if blob_path.exists() {
        let existing = fs::read(&blob_path)?;
        let actual = sha256_hex(&existing);
        if actual != sha256 {
            return Err(Error::Profile(format!(
                "corrupt profile blob {}: recorded sha256 {sha256}, actual {actual}",
                blob_path.display()
            )));
        }
        false
    } else {
        envelope::write_bytes_atomic(&blob_path, artifact)?;
        true
    };
    let stored_at = time::now_rfc3339();
    let record = ProfileRecord {
        sha256: sha256.clone(),
        tool: meta.tool.clone(),
        version: non_empty(meta.version.as_deref()),
        command: non_empty(meta.command.as_deref()),
        commit: meta.commit.clone(),
        binary_hash: meta.binary_hash.to_ascii_lowercase(),
        workload: meta.workload.clone(),
        size: artifact.len() as u64,
        stored_at: stored_at.clone(),
    };
    let metadata_path = metadata_path(results_dir, repo, &meta.commit, &sha256);
    Envelope::new(PROFILE_KIND, stored_at, record).write_atomic_sorted(&metadata_path)?;
    Ok(StoreOutcome {
        sha256,
        blob_path,
        metadata_path,
        blob_stored,
    })
}

/// Read every metadata record for `(repo, commit)`, sorted by content hash.
///
/// A missing directory is an empty list, not an error.
pub fn list_profiles(results_dir: &Path, repo: &str, commit: &str) -> Result<Vec<ProfileRecord>> {
    let dir = metadata_dir(results_dir, repo, commit);
    let mut records = Vec::new();
    if !dir.is_dir() {
        return Ok(records);
    }
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let record = Envelope::<ProfileRecord>::read(&path, PROFILE_KIND)?.data;
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        if record.sha256 != stem {
            return Err(Error::Profile(format!(
                "{}: record sha256 {} does not match file name",
                path.display(),
                record.sha256
            )));
        }
        records.push(record);
    }
    records.sort_by(|a, b| a.sha256.cmp(&b.sha256));
    Ok(records)
}

/// Read a stored blob back, verifying it still hashes to `sha256`.
pub fn get_profile(results_dir: &Path, sha256: &str) -> Result<Vec<u8>> {
    let sha256 = normalize_sha(sha256)?;
    let path = blob_path(results_dir, &sha256);
    let bytes = fs::read(&path)?;
    let actual = sha256_hex(&bytes);
    if actual != sha256 {
        return Err(Error::Profile(format!(
            "corrupt profile blob {}: recorded sha256 {sha256}, actual {actual}",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Render records as an aligned text table.
#[must_use]
pub fn render_table(records: &[ProfileRecord]) -> String {
    let mut out = String::new();
    writeln!(
        out,
        "{:<64}  {:<7}  {:<10}  {:>10}  {:<20}  WORKLOAD",
        "SHA256", "TOOL", "VERSION", "SIZE", "STORED_AT"
    )
    .expect("writing to a String cannot fail");
    for record in records {
        writeln!(
            out,
            "{:<64}  {:<7}  {:<10}  {:>10}  {:<20}  {}",
            record.sha256,
            record.tool,
            record.version.as_deref().unwrap_or("-"),
            record.size,
            record.stored_at,
            record.workload
        )
        .expect("writing to a String cannot fail");
    }
    out
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn validate_commit(commit: &str) -> Result<()> {
    if commit.contains(['/', '\\']) || commit == "." || commit == ".." {
        return Err(Error::Profile(format!(
            "--commit '{commit}' must be a non-empty path-safe identifier"
        )));
    }
    Ok(())
}

fn normalize_sha(value: &str) -> Result<String> {
    let sha = value.trim().to_ascii_lowercase();
    if !is_sha256_hex(&sha) {
        return Err(Error::Profile(format!(
            "--sha must be a 64-character hex SHA-256, got '{value}'"
        )));
    }
    Ok(sha)
}

fn safe_repo(repo: &str) -> String {
    repo.replace(['/', '\\'], "__")
}

fn metadata_dir(results_dir: &Path, repo: &str, commit: &str) -> PathBuf {
    results_dir
        .join("profiles")
        .join(safe_repo(repo))
        .join(commit)
}

fn metadata_path(results_dir: &Path, repo: &str, commit: &str, sha256: &str) -> PathBuf {
    metadata_dir(results_dir, repo, commit).join(format!("{sha256}.json"))
}

fn blob_path(results_dir: &Path, sha256: &str) -> PathBuf {
    results_dir.join("profiles").join("blobs").join(sha256)
}

#[cfg(test)]
mod tests {
    use super::{PROFILE_KIND, ProfileMeta, get_profile, list_profiles, sha256_hex, store_profile};
    use crate::envelope::Envelope;
    use crate::error::Error;
    use crate::test_support::TempDir;

    fn meta() -> ProfileMeta {
        ProfileMeta {
            tool: "samply".to_string(),
            version: Some("0.13.1".to_string()),
            command: Some("samply record -- ./target/release/demo".to_string()),
            commit: "abc123".to_string(),
            binary_hash: "a".repeat(64),
            workload: "parse 10k events".to_string(),
        }
    }

    fn assert_keys_sorted(text: &str, keys: &[&str]) {
        let data = &text[text.find("\"data\"").expect("data key")..];
        let mut last = 0;
        for key in keys {
            let needle = format!("\"{key}\"");
            let index = data
                .find(&needle)
                .unwrap_or_else(|| panic!("missing key {key}"));
            assert!(index >= last, "key {key} is out of order");
            last = index;
        }
    }

    #[test]
    fn sha256_matches_fips_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn store_is_idempotent() {
        let dir = TempDir::new("profile-idem");
        let artifact = b"profile artifact fixture";
        let first = store_profile(dir.path(), "WyattAu/demo", &meta(), artifact).unwrap();
        assert!(first.blob_stored);
        assert_eq!(std::fs::read(&first.blob_path).unwrap(), artifact);

        let second = store_profile(dir.path(), "WyattAu/demo", &meta(), artifact).unwrap();
        assert!(!second.blob_stored);
        assert_eq!(first.sha256, second.sha256);
        assert_eq!(first.blob_path, second.blob_path);
        assert_eq!(first.metadata_path, second.metadata_path);
        assert_eq!(std::fs::read(&first.blob_path).unwrap(), artifact);
        // One blob, one metadata record: no duplicates accumulate.
        let blobs = std::fs::read_dir(dir.path().join("profiles/blobs"))
            .unwrap()
            .count();
        assert_eq!(blobs, 1);
        assert_eq!(
            list_profiles(dir.path(), "WyattAu/demo", "abc123")
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn metadata_envelope_roundtrips() {
        let dir = TempDir::new("profile-meta");
        let artifact = b"profile metadata fixture";
        let stored = store_profile(dir.path(), "WyattAu/demo", &meta(), artifact).unwrap();

        let envelope =
            Envelope::<super::ProfileRecord>::read(&stored.metadata_path, PROFILE_KIND).unwrap();
        let record = envelope.data;
        assert_eq!(record.sha256, stored.sha256);
        assert_eq!(record.tool, "samply");
        assert_eq!(record.version.as_deref(), Some("0.13.1"));
        assert_eq!(
            record.command.as_deref(),
            Some("samply record -- ./target/release/demo")
        );
        assert_eq!(record.commit, "abc123");
        assert_eq!(record.binary_hash, "a".repeat(64));
        assert_eq!(record.workload, "parse 10k events");
        assert_eq!(record.size, artifact.len() as u64);
        assert_ne!(record.stored_at, "");

        let text = std::fs::read_to_string(&stored.metadata_path).unwrap();
        assert_keys_sorted(
            &text,
            &[
                "binary_hash",
                "command",
                "commit",
                "sha256",
                "size",
                "stored_at",
                "tool",
                "version",
                "workload",
            ],
        );
    }

    #[test]
    fn list_filters_by_repo_and_commit() {
        let dir = TempDir::new("profile-list");
        store_profile(dir.path(), "WyattAu/one", &meta(), b"one").unwrap();
        let mut other_commit = meta();
        other_commit.commit = "def456".to_string();
        store_profile(dir.path(), "WyattAu/one", &other_commit, b"two").unwrap();
        store_profile(dir.path(), "WyattAu/two", &meta(), b"three").unwrap();

        let records = list_profiles(dir.path(), "WyattAu/one", "abc123").unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].commit, "abc123");
        assert_eq!(
            list_profiles(dir.path(), "WyattAu/one", "missing").unwrap(),
            []
        );
        assert_eq!(
            list_profiles(dir.path(), "missing/repo", "abc123").unwrap(),
            []
        );
    }

    #[test]
    fn get_returns_exact_bytes() {
        let dir = TempDir::new("profile-get");
        let artifact = b"\x00profile bytes\xff with text\n".to_vec();
        let stored = store_profile(dir.path(), "WyattAu/demo", &meta(), &artifact).unwrap();
        assert_eq!(get_profile(dir.path(), &stored.sha256).unwrap(), artifact);
        // Hashes are case-insensitive on input, lowercase on disk.
        assert_eq!(
            get_profile(dir.path(), &stored.sha256.to_uppercase()).unwrap(),
            artifact
        );
    }

    #[test]
    fn corrupt_blob_is_loud() {
        let dir = TempDir::new("profile-corrupt");
        let stored = store_profile(dir.path(), "WyattAu/demo", &meta(), b"good bytes").unwrap();
        std::fs::write(&stored.blob_path, b"tampered bytes").unwrap();

        let error = get_profile(dir.path(), &stored.sha256).unwrap_err();
        assert!(matches!(error, Error::Profile(_)));
        assert!(error.to_string().contains("corrupt"), "{error}");

        // Re-storing the same artifact must not silently reuse the bad blob.
        let error = store_profile(dir.path(), "WyattAu/demo", &meta(), b"good bytes").unwrap_err();
        assert!(error.to_string().contains("corrupt"), "{error}");
    }

    #[test]
    fn missing_metadata_is_named() {
        let empty = ProfileMeta::default();
        let error = empty.validate().unwrap_err();
        let text = error.to_string();
        for field in ["--tool", "--commit", "--binary-hash", "--workload"] {
            assert!(text.contains(field), "error should name {field}: {text}");
        }

        let dir = TempDir::new("profile-missing");
        let error = store_profile(dir.path(), "", &meta(), b"x").unwrap_err();
        assert!(error.to_string().contains("--repo"), "{error}");
    }

    #[test]
    fn malformed_metadata_is_named() {
        let mut bad_tool = meta();
        bad_tool.tool = "flamegraph".to_string();
        assert!(
            bad_tool
                .validate()
                .unwrap_err()
                .to_string()
                .contains("--tool")
        );

        let mut bad_hash = meta();
        bad_hash.binary_hash = "not-a-hash".to_string();
        assert!(
            bad_hash
                .validate()
                .unwrap_err()
                .to_string()
                .contains("--binary-hash")
        );

        let mut bad_commit = meta();
        bad_commit.commit = "a/b".to_string();
        assert!(
            bad_commit
                .validate()
                .unwrap_err()
                .to_string()
                .contains("--commit")
        );
    }
}

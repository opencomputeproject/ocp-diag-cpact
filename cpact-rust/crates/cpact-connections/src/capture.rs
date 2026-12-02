// Copyright (c) 2025 Open Compute Project
// Licensed under the MIT License.
// SPDX-License-Identifier: MIT
//
// This source code is licensed under the MIT license found in the
// LICENSE file in the root directory of this source tree.

//! Record/replay capture format shared by every boundary.
//!
//! Plan, Phase 2b: "When golden output cannot be extracted from Python", lab traffic is
//! recorded once and replayed offline. A capture is one JSON file per boundary:
//!
//! ```json
//! {
//!   "format": "cpact-boundary-capture",
//!   "version": 1,
//!   "boundary": "http",
//!   "source": {"python_revision": "dc054283", "captured_at": "2026-11-02T10:00:00Z",
//!              "captured_by": "cpact-rust record", "host": "lab-07", "note": ""},
//!   "interactions": [{"key": {...request...}, "response": {...}}]
//! }
//! ```
//!
//! Replay is keyed by request: every key (serialized canonically) owns a FIFO of
//! responses, consumed in order. A request with no response left is a
//! [`ReplayMiss`] (a harness failure, never a Python exception).

use std::collections::VecDeque;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use cpact_pyshim::py_datetime::struct_time_from_epoch;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::b64;

/// Value of the `format` field.
pub const CAPTURE_FORMAT: &str = "cpact-boundary-capture";
/// Value of the `version` field.
pub const CAPTURE_VERSION: u32 = 1;

/// Provenance stamped into every capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSource {
    /// Python oracle revision the CPACT logic was translated from (or the Python
    /// checkout that produced the capture), e.g. `dc054283`.
    pub python_revision: String,
    /// UTC timestamp, `YYYY-MM-DDTHH:MM:SSZ`.
    pub captured_at: String,
    /// Tool that wrote the file (`cpact-rust record`, a Python capture script, ...).
    pub captured_by: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub note: String,
}

impl CaptureSource {
    /// A source stamped with the current UTC time.
    #[must_use]
    pub fn now(python_revision: &str, captured_by: &str) -> Self {
        Self {
            python_revision: python_revision.to_owned(),
            captured_at: utc_timestamp(SystemTime::now()),
            captured_by: captured_by.to_owned(),
            host: String::new(),
            note: String::new(),
        }
    }
}

/// One request/response pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interaction<K, R> {
    pub key: K,
    pub response: R,
}

/// A capture file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureFile<K, R> {
    pub format: String,
    pub version: u32,
    pub boundary: String,
    pub source: CaptureSource,
    pub interactions: Vec<Interaction<K, R>>,
}

/// Errors loading or saving a capture.
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("cannot read capture {path}: {source}")]
    Io { path: String, source: std::io::Error },
    #[error("invalid capture {path}: {source}")]
    Json { path: String, source: serde_json::Error },
    #[error("capture {path} has format {format:?} version {version}, boundary {boundary:?}; expected {CAPTURE_FORMAT:?} version {CAPTURE_VERSION}, boundary {expected:?}")]
    Mismatch { path: String, format: String, version: u32, boundary: String, expected: String },
}

impl<K: Serialize + DeserializeOwned, R: Serialize + DeserializeOwned> CaptureFile<K, R> {
    /// An empty capture for `boundary`.
    #[must_use]
    pub fn new(boundary: &str, source: CaptureSource) -> Self {
        Self {
            format: CAPTURE_FORMAT.to_owned(),
            version: CAPTURE_VERSION,
            boundary: boundary.to_owned(),
            source,
            interactions: Vec::new(),
        }
    }

    /// Read and validate a capture for `boundary`.
    ///
    /// # Errors
    /// I/O, JSON, or a format/version/boundary mismatch.
    pub fn load(path: &Path, boundary: &str) -> Result<Self, CaptureError> {
        let shown = path.display().to_string();
        let text = std::fs::read_to_string(path).map_err(|source| CaptureError::Io { path: shown.clone(), source })?;
        let file: Self = serde_json::from_str(&text).map_err(|source| CaptureError::Json { path: shown.clone(), source })?;
        if file.format != CAPTURE_FORMAT || file.version != CAPTURE_VERSION || file.boundary != boundary {
            return Err(CaptureError::Mismatch {
                path: shown,
                format: file.format,
                version: file.version,
                boundary: file.boundary,
                expected: boundary.to_owned(),
            });
        }
        Ok(file)
    }

    /// Write the capture (pretty JSON, UTF-8).
    ///
    /// # Errors
    /// I/O or serialization failure.
    pub fn save(&self, path: &Path) -> Result<(), CaptureError> {
        let shown = path.display().to_string();
        let text = serde_json::to_string_pretty(self).map_err(|source| CaptureError::Json { path: shown.clone(), source })?;
        std::fs::write(path, text).map_err(|source| CaptureError::Io { path: shown, source })
    }
}

/// A replayed request had no recorded response left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("replay: no recorded {boundary} interaction left for {key}")]
pub struct ReplayMiss {
    pub boundary: String,
    pub key: String,
}

/// Canonical text of a key (serde_json with `preserve_order`: field order is the
/// struct's declaration order, so equal keys serialize identically).
fn canonical<K: Serialize>(key: &K) -> String {
    serde_json::to_string(key).unwrap_or_else(|e| format!("<unserializable key: {e}>"))
}

/// Responses by request key, consumed in recorded order.
#[derive(Debug)]
pub struct ReplayStore<R> {
    boundary: String,
    source: CaptureSource,
    queues: Mutex<IndexMap<String, VecDeque<R>>>,
}

impl<R: Clone> ReplayStore<R> {
    /// Build from a loaded capture.
    #[must_use]
    pub fn from_capture<K: Serialize>(file: CaptureFile<K, R>) -> Self {
        let mut queues: IndexMap<String, VecDeque<R>> = IndexMap::new();
        for it in file.interactions {
            queues.entry(canonical(&it.key)).or_default().push_back(it.response);
        }
        Self { boundary: file.boundary, source: file.source, queues: Mutex::new(queues) }
    }

    /// Provenance of the replayed capture.
    #[must_use]
    pub fn source(&self) -> &CaptureSource {
        &self.source
    }

    /// Next response for `key`.
    ///
    /// # Errors
    /// [`ReplayMiss`] when nothing (more) was recorded for `key`.
    pub fn take<K: Serialize>(&self, key: &K) -> Result<R, ReplayMiss> {
        let k = canonical(key);
        let mut queues = self.queues.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        queues
            .get_mut(&k)
            .and_then(VecDeque::pop_front)
            .ok_or_else(|| ReplayMiss { boundary: self.boundary.clone(), key: k })
    }

    /// Keys with responses that were never requested (a replay that finishes with
    /// leftovers took a different path than the recording).
    #[must_use]
    pub fn unconsumed(&self) -> Vec<String> {
        let queues = self.queues.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        queues.iter().filter(|(_, q)| !q.is_empty()).map(|(k, _)| k.clone()).collect()
    }
}

/// Collects interactions observed through a real impl.
#[derive(Debug)]
pub struct Recorder<K, R> {
    boundary: String,
    source: CaptureSource,
    entries: Mutex<Vec<Interaction<K, R>>>,
}

impl<K: Clone + Serialize + DeserializeOwned, R: Clone + Serialize + DeserializeOwned> Recorder<K, R> {
    #[must_use]
    pub fn new(boundary: &str, source: CaptureSource) -> Self {
        Self { boundary: boundary.to_owned(), source, entries: Mutex::new(Vec::new()) }
    }

    /// Append one interaction.
    pub fn record(&self, key: K, response: R) {
        let mut entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        entries.push(Interaction { key, response });
    }

    /// Snapshot as a capture file.
    #[must_use]
    pub fn to_capture(&self) -> CaptureFile<K, R> {
        let entries = self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = CaptureFile::new(&self.boundary, self.source.clone());
        file.interactions = entries.clone();
        file
    }

    /// Number of recorded interactions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(std::sync::PoisonError::into_inner).len()
    }

    /// True when nothing was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Bytes in a capture: a JSON string when valid UTF-8, else `{"b64": "..."}`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CapturedBytes(pub Vec<u8>);

impl Serialize for CapturedBytes {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match std::str::from_utf8(&self.0) {
            Ok(text) => s.serialize_str(text),
            Err(_) => {
                #[derive(Serialize)]
                struct B64<'a> {
                    b64: &'a str,
                }
                B64 { b64: &b64::encode(&self.0) }.serialize(s)
            }
        }
    }
}

impl<'de> Deserialize<'de> for CapturedBytes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Text(String),
            B64 { b64: String },
        }
        match Repr::deserialize(d)? {
            Repr::Text(t) => Ok(Self(t.into_bytes())),
            Repr::B64 { b64: text } => {
                b64::decode_lenient(text.as_bytes()).map(Self).map_err(serde::de::Error::custom)
            }
        }
    }
}

impl From<&[u8]> for CapturedBytes {
    fn from(b: &[u8]) -> Self {
        Self(b.to_vec())
    }
}

impl From<&str> for CapturedBytes {
    fn from(s: &str) -> Self {
        Self(s.as_bytes().to_vec())
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ` for `t` (UTC; times before 1970 clamp to the epoch).
#[must_use]
pub fn utc_timestamp(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let st = struct_time_from_epoch(i64::try_from(secs).unwrap_or(i64::MAX), 0);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        st.tm_year, st.tm_mon, st.tm_mday, st.tm_hour, st.tm_min, st.tm_sec
    )
}

impl fmt::Display for CaptureSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "python {} captured {} by {}", self.python_revision, self.captured_at, self.captured_by)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timestamp_format() {
        assert_eq!(utc_timestamp(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(utc_timestamp(UNIX_EPOCH + Duration::from_secs(1_793_685_563)), "2026-11-03T05:59:23Z");
        assert_eq!(utc_timestamp(UNIX_EPOCH + Duration::from_secs(951_782_400)), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn captured_bytes_roundtrip() {
        let t = CapturedBytes::from("héllo");
        assert_eq!(serde_json::to_string(&t).unwrap(), "\"héllo\"");
        let b = CapturedBytes(vec![0xff, 0x00, 0x81]);
        let s = serde_json::to_string(&b).unwrap();
        assert_eq!(s, "{\"b64\":\"/wCB\"}");
        assert_eq!(serde_json::from_str::<CapturedBytes>(&s).unwrap(), b);
    }

    #[test]
    fn replay_is_fifo_per_key_and_reports_misses() {
        let mut file: CaptureFile<String, u32> = CaptureFile::new("t", CaptureSource::now("dc054283", "test"));
        file.interactions.push(Interaction { key: "a".into(), response: 1 });
        file.interactions.push(Interaction { key: "b".into(), response: 2 });
        file.interactions.push(Interaction { key: "a".into(), response: 3 });
        let store = ReplayStore::from_capture(file);
        assert_eq!(store.take(&"a").unwrap(), 1);
        assert_eq!(store.take(&"a").unwrap(), 3);
        let miss = store.take(&"a").unwrap_err();
        assert_eq!(miss.to_string(), "replay: no recorded t interaction left for \"a\"");
        assert_eq!(store.unconsumed(), vec!["\"b\"".to_owned()]);
    }

    #[test]
    fn save_load_validates_boundary() {
        let dir = std::env::temp_dir().join(format!("cpact_capture_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.json");
        let rec: Recorder<String, String> = Recorder::new("docker", CaptureSource::now("dc054283", "test"));
        rec.record("k".into(), "v".into());
        rec.to_capture().save(&path).unwrap();
        let back: CaptureFile<String, String> = CaptureFile::load(&path, "docker").unwrap();
        assert_eq!(back.interactions.len(), 1);
        assert!(matches!(CaptureFile::<String, String>::load(&path, "http"), Err(CaptureError::Mismatch { .. })));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

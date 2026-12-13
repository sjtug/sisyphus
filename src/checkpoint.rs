use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sisyphus_schema::config::TimeSpan;
use thiserror::Error;

use crate::systemd::Outcome;

/// Maximum number of recently consumed invocation IDs retained per worker for deduplication.
pub const MAX_CONSUMED_INVOCATIONS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopReason {
    Operator,
    Timeout,
    Shutdown,
}

/// Persisted reservation for an active or in-flight systemd launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutstandingLaunch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    pub requested_at: DateTime<Utc>,
    pub scheduled: bool,
    pub attempt: u32,
    #[serde(default)]
    pub stop_requested: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_requested_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_since: Option<DateTime<Utc>>,
}

impl OutstandingLaunch {
    pub(crate) fn new(
        requested_at: DateTime<Utc>,
        scheduled: bool,
        attempt: u32,
        timeout: Option<TimeSpan>,
    ) -> Self {
        Self {
            invocation_id: None,
            requested_at,
            scheduled,
            attempt,
            timeout,
            deadline: None,
            stop_requested: false,
            stop_reason: None,
            stop_requested_at: None,
            missing_since: None,
        }
    }

    pub(crate) fn observe_start(&mut self, started: Option<DateTime<Utc>>) {
        let Some(timeout) = self.timeout else { return };
        let budget = timeout.to_chrono_duration();
        let fallback = self.requested_at.checked_add_signed(budget);
        // Only refine a provisional deadline. Once the actual start has
        // been observed, a restart or later observation cannot reset it.
        if self.deadline.is_none() || self.deadline == fallback {
            self.deadline = started
                .and_then(|at| at.checked_add_signed(budget))
                .or(fallback);
        }
    }

    pub(crate) fn reason(&self) -> Option<StopReason> {
        // v0.0.4 only recorded operator cancellation as a boolean.
        self.stop_reason
            .or(self.stop_requested.then_some(StopReason::Operator))
    }

    pub(crate) fn request_stop(&mut self, reason: StopReason) {
        if self.reason().is_none() {
            self.stop_requested = true;
            self.stop_reason = Some(reason);
            self.stop_requested_at = Some(Utc::now());
        }
    }

    pub(crate) fn outcome(&self, actual: Outcome, finished: DateTime<Utc>) -> Outcome {
        if self.stop_requested_at.is_some_and(|t| finished < t) {
            return actual;
        }
        match self.reason() {
            Some(StopReason::Timeout) => Outcome::Timeout,
            Some(StopReason::Operator | StopReason::Shutdown) => Outcome::Canceled,
            None => actual,
        }
    }
}

/// Per-worker persisted checkpoint entry.
///
/// Preserves Go `lug`'s exact legacy keys (`last_invoke_time`, `last_finished`, `result`)
/// so existing production `checkpoint.json` files load seamlessly without triggering a
/// thundering herd of resyncs on cutover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerCheckpoint {
    pub last_invoke_time: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_finished: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<bool>,

    // Additive fields ignored by legacy Go lug and defaulted when reading legacy files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_start_time: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_finished: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_duration_ns: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub current_attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outstanding: Option<OutstandingLaunch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_invocations: Vec<String>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub worker_info: BTreeMap<String, WorkerCheckpoint>,
}

#[derive(Debug, Error)]
pub enum CheckpointError {
    #[error("checkpoint I/O error on {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("checkpoint JSON error on {path:?}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// Loads `checkpoint.json` if present, returning `Ok(None)` if the file does not exist.
pub fn load_checkpoint(path: &Path) -> Result<Option<Checkpoint>, CheckpointError> {
    let data = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(CheckpointError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let ckpt =
        serde_json::from_slice::<Checkpoint>(&data).map_err(|source| CheckpointError::Json {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(Some(ckpt))
}

/// Atomically and durably writes `checkpoint.json` (`.tmp` + file `sync_all` + `rename` + parent dir `sync_all`).
pub fn save_checkpoint(path: &Path, checkpoint: &Checkpoint) -> Result<(), CheckpointError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    fs::create_dir_all(parent).map_err(|source| CheckpointError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("checkpoint.json");
    let tmp_path = parent.join(format!("{file_name}.{}.tmp", std::process::id()));

    let bytes = serde_json::to_vec_pretty(checkpoint).map_err(|source| CheckpointError::Json {
        path: path.to_path_buf(),
        source,
    })?;

    {
        let mut file = File::create(&tmp_path).map_err(|source| CheckpointError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.write_all(&bytes)
            .map_err(|source| CheckpointError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        file.sync_all().map_err(|source| CheckpointError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    fs::rename(&tmp_path, path).map_err(|source| CheckpointError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    let dir = File::open(parent).map_err(|source| CheckpointError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    dir.sync_all().map_err(|source| CheckpointError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    Ok(())
}

/// Records an invocation ID in a bounded ring-like Vec (last [`MAX_CONSUMED_INVOCATIONS`] entries).
pub fn push_consumed_invocation(list: &mut Vec<String>, invocation_id: &str) {
    if invocation_id.is_empty() {
        return;
    }
    if list.iter().any(|existing| existing == invocation_id) {
        return;
    }
    list.push(invocation_id.to_owned());
    if list.len() > MAX_CONSUMED_INVOCATIONS {
        let excess = list.len() - MAX_CONSUMED_INVOCATIONS;
        list.drain(0..excess);
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn loads_legacy_go_checkpoint_json() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("checkpoint.json");
        fs::write(
            &path,
            r#"{
  "worker_info": {
    "kali": {
      "last_invoke_time": "2026-11-21T10:00:00Z",
      "last_finished": "2026-11-21T10:12:34.123456Z",
      "result": true
    },
    "old-only-invoke": {
      "last_invoke_time": "2026-11-20T08:00:00+08:00"
    }
  }
}"#,
        )
        .unwrap();

        let ckpt = load_checkpoint(&path).unwrap().expect("checkpoint exists");
        assert_eq!(ckpt.worker_info.len(), 2);

        let kali = &ckpt.worker_info["kali"];
        assert_eq!(kali.result, Some(true));
        assert!(kali.last_finished.is_some());
        assert_eq!(kali.consecutive_failures, 0);
        assert!(kali.outstanding.is_none());
        assert!(kali.consumed_invocations.is_empty());

        let old = &ckpt.worker_info["old-only-invoke"];
        assert_eq!(old.result, None);
        assert_eq!(old.last_finished, None);
    }

    #[test]
    fn atomic_save_and_roundtrip_with_additive_fields() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("nested").join("checkpoint.json");

        let now = Utc::now();
        let mut ckpt = Checkpoint::default();
        ckpt.worker_info.insert(
            "debian".to_owned(),
            WorkerCheckpoint {
                last_invoke_time: now,
                last_finished: Some(now),
                result: Some(true),
                last_outcome: Some(Outcome::Success),
                last_exit_code: Some(0),
                last_start_time: Some(now),
                last_attempt_finished: Some(now),
                last_duration_ns: Some(42_000_000_000),
                consecutive_failures: 0,
                current_attempt: 1,
                next_retry_at: None,
                outstanding: Some(OutstandingLaunch {
                    invocation_id: Some("abcdef0123456789abcdef0123456789".to_owned()),
                    requested_at: now,
                    scheduled: true,
                    attempt: 1,
                    timeout: Some(TimeSpan::from_secs(60)),
                    deadline: Some(now),
                    stop_reason: Some(StopReason::Timeout),
                    stop_requested: true,
                    stop_requested_at: Some(now),
                    missing_since: None,
                }),
                consumed_invocations: vec!["inv-1".to_owned()],
            },
        );

        save_checkpoint(&path, &ckpt).unwrap();
        let loaded = load_checkpoint(&path).unwrap().unwrap();
        assert_eq!(loaded, ckpt);
    }

    #[test]
    fn legacy_outstanding_and_storage_errors() {
        let old: OutstandingLaunch = serde_json::from_str(
            r#"{
            "requested_at":"2026-11-21T10:00:00Z", "scheduled":true,
            "attempt":1, "stop_requested":true
        }"#,
        )
        .unwrap();
        assert_eq!(old.reason(), Some(StopReason::Operator));
        assert_eq!(old.timeout, None);
        assert_eq!(old.deadline, None);
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("checkpoint.json");
        assert!(load_checkpoint(&path).unwrap().is_none());
        assert!(matches!(
            load_checkpoint(tmp.path()),
            Err(CheckpointError::Io { .. })
        ));
        for invalid in ["{", "{}"] {
            std::fs::write(&path, invalid).unwrap();
            assert!(matches!(
                load_checkpoint(&path),
                Err(CheckpointError::Json { .. })
            ));
        }
    }

    #[test]
    fn consumed_invocations_bounded_to_max() {
        let mut ids = Vec::new();
        for i in 0..12 {
            push_consumed_invocation(&mut ids, &format!("inv-{i}"));
        }
        assert_eq!(ids.len(), MAX_CONSUMED_INVOCATIONS);
        assert_eq!(ids.first().map(String::as_str), Some("inv-4"));
        assert_eq!(ids.last().map(String::as_str), Some("inv-11"));
    }
}

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::error;

use crate::systemd::Outcome;

/// Durable completion record written by `sisyphus record` in `ExecStopPost=`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub invocation_id: String,
    pub unit_name: String,
    pub instance: String,
    pub worker: String,
    pub service_result: String,
    pub exit_code: String,
    pub exit_status: i32,
    pub outcome: Outcome,
    pub start_time: Option<DateTime<Utc>>,
    pub finish_time: DateTime<Utc>,
    pub duration_ns: u64,
    pub cpu_usage_nsec: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub memory_peak_bytes: u64,
}

/// A parsed pending run record paired with its file path on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRecord {
    pub path: PathBuf,
    pub record: RunRecord,
}

#[derive(Debug, Error)]
pub enum RunlogError {
    #[error("I/O error on {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

fn sanitize_record_stem(invocation_id: &str, finish_time: DateTime<Utc>) -> String {
    let cleaned: String = invocation_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    if cleaned.is_empty() {
        format!(
            "anon-{}-{}",
            finish_time.timestamp_nanos_opt().unwrap_or(0),
            std::process::id()
        )
    } else {
        cleaned
    }
}

/// Durably writes `<runs_dir>/<invocation_id>.json` using:
/// 1. `create_dir_all(runs_dir)`
/// 2. write `<stem>.json.tmp` + `file.sync_all()`
/// 3. atomic `rename` to `<stem>.json`
/// 4. `File::open(runs_dir)` + `dir.sync_all()` (parent directory `fsync`)
pub fn write_record(runs_dir: &Path, record: &RunRecord) -> Result<PathBuf, RunlogError> {
    fs::create_dir_all(runs_dir).map_err(|source| RunlogError::Io {
        path: runs_dir.to_path_buf(),
        source,
    })?;

    let stem = sanitize_record_stem(&record.invocation_id, record.finish_time);
    let final_path = runs_dir.join(format!("{stem}.json"));
    let tmp_path = runs_dir.join(format!("{stem}.{}.json.tmp", std::process::id()));

    let bytes = serde_json::to_vec_pretty(record)?;
    {
        let mut file = File::create(&tmp_path).map_err(|source| RunlogError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.write_all(&bytes).map_err(|source| RunlogError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        file.sync_all().map_err(|source| RunlogError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    fs::rename(&tmp_path, &final_path).map_err(|source| RunlogError::Io {
        path: final_path.clone(),
        source,
    })?;

    let dir = File::open(runs_dir).map_err(|source| RunlogError::Io {
        path: runs_dir.to_path_buf(),
        source,
    })?;
    dir.sync_all().map_err(|source| RunlogError::Io {
        path: runs_dir.to_path_buf(),
        source,
    })?;

    Ok(final_path)
}

/// Loads all valid pending `*.json` completion records from `runs_dir`, sorted by
/// `(finish_time, invocation_id)` ascending.
///
/// Ignores `*.tmp` and `*.corrupt` files. Unparseable `*.json` files are quarantined
/// by renaming them to `<filename>.corrupt` with an error log so they never block
/// subsequent reconciles.
pub fn load_pending(runs_dir: &Path) -> Result<Vec<PendingRecord>, RunlogError> {
    let entries = match fs::read_dir(runs_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(RunlogError::Io {
                path: runs_dir.to_path_buf(),
                source,
            });
        }
    };

    let mut records = Vec::new();
    for entry_res in entries {
        let entry = match entry_res {
            Ok(e) => e,
            Err(err) => {
                error!(dir = ?runs_dir, error = %err, "failed to read runlog directory entry");
                continue;
            }
        };

        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !file_name.ends_with(".json") {
            continue;
        }

        let content = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                error!(path = ?path, error = %err, "failed to read runlog record");
                continue;
            }
        };

        match serde_json::from_slice::<RunRecord>(&content) {
            Ok(record) => records.push(PendingRecord { path, record }),
            Err(err) => {
                let corrupt_path = path.with_file_name(format!("{file_name}.corrupt"));
                error!(
                    path = ?path,
                    quarantine = ?corrupt_path,
                    error = %err,
                    "quarantining unparseable runlog record"
                );
                let _ = fs::rename(&path, &corrupt_path);
            }
        }
    }

    records.sort_by(|a, b| {
        a.record
            .finish_time
            .cmp(&b.record.finish_time)
            .then_with(|| a.record.invocation_id.cmp(&b.record.invocation_id))
    });

    Ok(records)
}

/// Removes a consumed run record, ignoring `NotFound`.
pub fn remove_record(path: &Path) -> Result<(), RunlogError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(RunlogError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use tempfile::TempDir;

    use super::*;

    fn sample_record(inv: &str, worker: &str, finish_time: DateTime<Utc>) -> RunRecord {
        RunRecord {
            invocation_id: inv.to_owned(),
            unit_name: format!("sisyphus-sync@{worker}.service"),
            instance: worker.to_owned(),
            worker: worker.to_owned(),
            service_result: "success".to_owned(),
            exit_code: "exited".to_owned(),
            exit_status: 0,
            outcome: Outcome::Success,
            start_time: Some(finish_time - Duration::seconds(5)),
            finish_time,
            duration_ns: 5_000_000_000,
            cpu_usage_nsec: 123_000,
            io_read_bytes: 4096,
            io_write_bytes: 8192,
            memory_peak_bytes: 16 * 1024 * 1024,
        }
    }

    #[test]
    fn write_load_order_and_remove_records() {
        let tmp = TempDir::new().unwrap();
        let runs_dir = tmp.path().join("runs");

        // Missing dir returns empty vec cleanly.
        assert!(load_pending(&runs_dir).unwrap().is_empty());

        let t2 = Utc::now();
        let t1 = t2 - Duration::seconds(10);

        let rec2 = sample_record("inv-2", "beta", t2);
        let rec1 = sample_record("inv-1", "alpha", t1);

        let p2 = write_record(&runs_dir, &rec2).unwrap();
        let p1 = write_record(&runs_dir, &rec1).unwrap();

        // Stray .tmp file must be ignored.
        fs::write(runs_dir.join("in-progress.json.tmp"), b"{partial").unwrap();

        let pending = load_pending(&runs_dir).unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].record, rec1);
        assert_eq!(pending[0].path, p1);
        assert_eq!(pending[1].record, rec2);
        assert_eq!(pending[1].path, p2);

        remove_record(&p1).unwrap();
        // Removing again ignores NotFound.
        remove_record(&p1).unwrap();

        let remaining = load_pending(&runs_dir).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].record, rec2);
    }

    #[test]
    fn quarantines_corrupt_json_files() {
        let tmp = TempDir::new().unwrap();
        let runs_dir = tmp.path().join("runs");
        fs::create_dir_all(&runs_dir).unwrap();

        let bad_path = runs_dir.join("broken.json");
        fs::write(&bad_path, b"not valid json {{{").unwrap();

        let good = sample_record("inv-good", "kali", Utc::now());
        write_record(&runs_dir, &good).unwrap();

        let pending = load_pending(&runs_dir).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].record, good);
        assert!(!bad_path.exists());
        assert!(runs_dir.join("broken.json.corrupt").exists());
    }
}

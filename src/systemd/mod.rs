#[cfg(target_os = "linux")]
pub mod dbus;
pub mod fake;

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use sisyphus_schema::systemd::{
    MAX_UNIT_NAME_LEN, NamingError, decode_instance, encode_instance, repo_from_unit_name,
    unit_list_pattern, unit_name, validate_template,
};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Normalized outcome for a sync attempt or final sync cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Success,
    Fail,
    Timeout,
    Canceled,
    Unknown,
}

impl Outcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Fail => "fail",
            Self::Timeout => "timeout",
            Self::Canceled => "canceled",
            Self::Unknown => "unknown",
        }
    }

    pub const fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }

    /// Whether this final outcome counts toward legacy `fail_sync`.
    ///
    /// Canceled runs (manual stop) never increment `fail_sync`.
    pub const fn is_failure_for_legacy(self) -> bool {
        matches!(self, Self::Fail | Self::Timeout | Self::Unknown)
    }
}

/// Maps systemd D-Bus `org.freedesktop.systemd1.Service.ExecMainCode` (`siginfo` `si_code`)
/// integers to the same lowercase strings systemd passes in `ExecStopPost` `$EXIT_CODE`.
pub const fn exec_main_code_from_dbus(code: i32) -> &'static str {
    match code {
        1 => "exited", // CLD_EXITED
        2 => "killed", // CLD_KILLED
        3 => "dumped", // CLD_DUMPED
        _ => "",
    }
}

/// Classifies a unit completion into an [`Outcome`].
///
/// Matches both `ExecStopPost` env vars (`SERVICE_RESULT`, `EXIT_CODE`, `EXIT_STATUS`)
/// and D-Bus `UnitState` properties (after [`exec_main_code_from_dbus`]).
pub fn classify_outcome(
    service_result: &str,
    exit_code: &str,
    exit_status: i32,
    canceled: bool,
) -> Outcome {
    if canceled {
        return Outcome::Canceled;
    }
    if service_result == "success" && exit_code == "exited" && exit_status == 0 {
        return Outcome::Success;
    }
    if service_result == "success" {
        // Explicit `systemctl stop` sets SERVICE_RESULT=success even when the process
        // exited via SIGTERM/non-zero status.
        return Outcome::Canceled;
    }
    if service_result == "timeout" || exit_status == 124 {
        return Outcome::Timeout;
    }
    Outcome::Fail
}

/// Snapshot of a systemd service unit's runtime state and cgroup accounting counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitState {
    pub name: String,
    pub load_state: String,
    pub active_state: String,
    pub sub_state: String,
    /// A systemd job is queued or executing, even if the unit is still inactive.
    #[serde(default)]
    pub job_pending: bool,
    pub result: String,
    pub exec_main_code: String,
    pub exec_main_status: i32,
    pub invocation_id: String,
    pub start_time: Option<DateTime<Utc>>,
    pub exit_time: Option<DateTime<Utc>>,
    pub memory_current: u64,
    #[serde(default)]
    pub memory_anon: u64,
    pub memory_peak: u64,
    pub cpu_usage_nsec: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub tasks_current: u64,
}

impl UnitState {
    pub fn is_running(&self) -> bool {
        matches!(
            self.active_state.as_str(),
            "active" | "activating" | "reloading"
        )
    }

    pub fn is_stopping(&self) -> bool {
        self.active_state == "deactivating"
    }

    pub fn is_live(&self) -> bool {
        self.is_running() || self.is_stopping()
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self.active_state.as_str(), "inactive" | "failed")
    }
}

/// Matches a simple single-wildcard systemd unit list pattern (e.g. `"sisyphus-sync@*.service"`).
pub fn matches_unit_pattern(pattern: &str, unit: &str) -> bool {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            unit.starts_with(prefix)
                && unit.ends_with(suffix)
                && unit.len() >= prefix.len() + suffix.len()
        }
        None => unit == pattern,
    }
}

#[derive(Debug, Error)]
pub enum SystemdError {
    #[error("systemd D-Bus error: {0}")]
    Dbus(String),

    #[error("systemd job for unit {unit:?} finished with result {result:?}")]
    JobFailed { unit: String, result: String },

    #[error("timed out waiting for systemd to {action} unit {unit:?}")]
    Timeout { unit: String, action: &'static str },

    #[error("systemd D-Bus backend is only supported on Linux")]
    UnsupportedPlatform,

    #[error("{0}")]
    Other(String),
}

/// Async interface to systemd unit lifecycle, inspection, and signal subscription.
pub trait SystemdClient: Send + Sync {
    /// Enqueue a start. Success does not imply the new invocation is visible or running.
    fn start_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>>;
    /// Enqueue a stop (or succeed if absent). Reconcile to observe completion.
    fn stop_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>>;
    fn reset_failed_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>>;
    fn get_unit_state<'a>(
        &'a self,
        unit: &'a str,
    ) -> BoxFuture<'a, Result<Option<UnitState>, SystemdError>>;
    fn list_units_by_pattern<'a>(
        &'a self,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<Vec<UnitState>, SystemdError>>;
    fn subscribe<'a>(
        &'a self,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<tokio::sync::mpsc::Receiver<()>, SystemdError>>;
}

/// Reads the cgroup v2 `anon` byte counter from `<cgroup_root>/<control_group>/memory.stat`.
///
/// Rejects empty, root (`"/"`), or parent-traversing `control_group` paths so an unloaded or
/// inactive systemd unit (whose D-Bus `ControlGroup` property is `""`) never reads the host's
/// root `/sys/fs/cgroup/memory.stat`. Returns `0` when the cgroup or `memory.stat` is absent.
pub fn read_cgroup_memory_anon(cgroup_root: &Path, control_group: &str) -> u64 {
    let rel = control_group.trim_start_matches('/');
    if rel.is_empty() {
        return 0;
    }
    let rel_path = Path::new(rel);
    if rel_path.components().any(|c| {
        !matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    }) {
        return 0;
    }

    let stat_path = cgroup_root.join(rel_path).join("memory.stat");
    let Ok(contents) = std::fs::read_to_string(stat_path) else {
        return 0;
    };
    parse_memory_stat_anon(&contents)
}

/// Parses the exact `anon <bytes>` line from cgroup v2 `memory.stat` contents (ignoring `anon_thp`).
pub fn parse_memory_stat_anon(contents: &str) -> u64 {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("anon ")
            && let Ok(val) = rest.trim().parse::<u64>()
        {
            return val;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_outcome_covers_all_cases() {
        assert_eq!(
            classify_outcome("success", "exited", 0, false),
            Outcome::Success
        );
        assert_eq!(
            classify_outcome("success", "exited", 0, true),
            Outcome::Canceled
        );
        assert_eq!(
            classify_outcome("success", "killed", 15, false),
            Outcome::Canceled
        );
        assert_eq!(
            classify_outcome("success", "exited", 143, false),
            Outcome::Canceled
        );
        assert_eq!(
            classify_outcome("timeout", "killed", 9, false),
            Outcome::Timeout
        );
        assert_eq!(
            classify_outcome("exit-code", "exited", 124, false),
            Outcome::Timeout
        );
        assert_eq!(
            classify_outcome("exit-code", "exited", 42, false),
            Outcome::Fail
        );
        assert_eq!(
            classify_outcome("signal", "killed", 9, false),
            Outcome::Fail
        );
        assert_eq!(
            classify_outcome("oom-kill", "killed", 9, false),
            Outcome::Fail
        );
    }

    #[test]
    fn exec_main_code_maps_dbus_constants() {
        assert_eq!(exec_main_code_from_dbus(1), "exited");
        assert_eq!(exec_main_code_from_dbus(2), "killed");
        assert_eq!(exec_main_code_from_dbus(3), "dumped");
        assert_eq!(exec_main_code_from_dbus(0), "");
        assert_eq!(exec_main_code_from_dbus(99), "");
    }

    #[test]
    fn pattern_matching_works() {
        assert!(matches_unit_pattern(
            "sisyphus-sync@*.service",
            "sisyphus-sync@kali.service"
        ));
        assert!(matches_unit_pattern(
            "sisyphus-sync@*.service",
            "sisyphus-sync@a_s__b.service"
        ));
        assert!(!matches_unit_pattern(
            "sisyphus-sync@*.service",
            "sisyphus.service"
        ));
        assert!(!matches_unit_pattern(
            "sisyphus-sync@*.service",
            "sisyphus-sync@kali.socket"
        ));
    }

    #[test]
    fn unit_state_helpers() {
        let mut st = UnitState {
            active_state: "active".to_owned(),
            ..Default::default()
        };
        assert!(st.is_running());
        assert!(st.is_live());
        assert!(!st.is_stopping());
        assert!(!st.is_terminal());

        st.active_state = "deactivating".to_owned();
        assert!(!st.is_running());
        assert!(st.is_stopping());
        assert!(st.is_live());
        assert!(!st.is_terminal());

        st.active_state = "failed".to_owned();
        assert!(!st.is_live());
        assert!(st.is_terminal());
    }

    #[test]
    fn cgroup_memory_anon_parses_unit_stat_and_rejects_root_or_traversal() {
        let dir = tempfile::tempdir().unwrap();
        // Host root memory.stat must NEVER be read when ControlGroup is "" or "/".
        std::fs::write(dir.path().join("memory.stat"), "anon 999999999\n").unwrap();

        let unit_cg = dir
            .path()
            .join("sisyphus.slice/sisyphus-sync.slice/sisyphus-sync@alpine.service");
        std::fs::create_dir_all(&unit_cg).unwrap();
        std::fs::write(
            unit_cg.join("memory.stat"),
            "anon_thp 2097152\nfile 44000000000\nanon 12582912\nslab_reclaimable 500000000\n",
        )
        .unwrap();

        assert_eq!(read_cgroup_memory_anon(dir.path(), ""), 0);
        assert_eq!(read_cgroup_memory_anon(dir.path(), "/"), 0);
        assert_eq!(read_cgroup_memory_anon(dir.path(), "../escape"), 0);
        assert_eq!(
            read_cgroup_memory_anon(
                dir.path(),
                "/sisyphus.slice/sisyphus-sync.slice/sisyphus-sync@alpine.service"
            ),
            12_582_912
        );
        assert_eq!(
            read_cgroup_memory_anon(
                dir.path(),
                "/sisyphus.slice/sisyphus-sync.slice/sisyphus-sync@missing.service"
            ),
            0
        );
    }
}

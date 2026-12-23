use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sisyphus_schema::config::{
    Backend, CliOverrides, Config, LogLevel, ResolvedRepo, ServeMode, SyncInterval, SyncType,
    TimeSpan,
};
use thiserror::Error;
use tokio::sync::{Mutex, mpsc, watch};
use tracing::{debug, error, info, warn};

use crate::checkpoint::{
    Checkpoint, OutstandingLaunch, StopReason, WorkerCheckpoint, load_checkpoint,
    push_consumed_invocation, save_checkpoint,
};
use crate::local_runner::{LocalCompletion, LocalRunner};
use crate::metrics::{ManagerMetricsSnapshot, SisyphusMetrics, WorkerMetricsSnapshot};
use crate::runlog::{PendingRecord, RunRecord, load_pending, remove_record};
use crate::systemd::{
    Outcome, SystemdClient, SystemdError, UnitState, classify_outcome, repo_from_unit_name,
    unit_list_pattern, unit_name,
};

const DEFAULT_UNSPECIFIED_INTERVAL: TimeSpan = TimeSpan::from_secs(31_536_000); // 1 year, matching Go lug
const CLOCK_SKEW_TOLERANCE_SECS: i64 = 2;

/// Backwards-compatible public worker status emitted by `GET /sisyphus/v1/manager/summary`
/// (and legacy alias `GET /lug/v1/manager/summary`).
///
/// Legacy fields (`Result`, `LastFinished`, `Idle`) are always present; additive fields
/// (`State`, `LastOutcome`, `CurrentStartTime`, `LastAttemptFinished`, `ConsecutiveFailures`,
/// `NextRetryAt`) let frontends and MirrorZ generators distinguish an active sync/retry from a
/// terminal failure and surface timeout vs failure outcomes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerStatusSimple {
    #[serde(rename = "Result")]
    pub result: bool,
    #[serde(rename = "LastFinished")]
    pub last_finished: DateTime<Utc>,
    #[serde(rename = "Idle")]
    pub idle: bool,
    #[serde(rename = "State", default)]
    pub state: String,
    #[serde(
        rename = "LastOutcome",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_outcome: Option<Outcome>,
    #[serde(
        rename = "CurrentStartTime",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub current_start_time: Option<DateTime<Utc>>,
    #[serde(
        rename = "LastAttemptFinished",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub last_attempt_finished: Option<DateTime<Utc>>,
    #[serde(rename = "ConsecutiveFailures", default)]
    pub consecutive_failures: u32,
    #[serde(
        rename = "NextRetryAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub next_retry_at: Option<DateTime<Utc>>,
    #[serde(
        rename = "RedirectTarget",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub redirect_target: Option<String>,
}

/// Backwards-compatible public manager summary emitted by `GET /sisyphus/v1/manager/summary`
/// (and legacy alias `GET /lug/v1/manager/summary`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerStatusSummary {
    #[serde(rename = "Running")]
    pub running: bool,
    #[serde(rename = "WorkerStatus")]
    pub worker_status: BTreeMap<String, WorkerStatusSimple>,
}

/// Rich worker status returned by `/sisyphus/v1/admin/*` endpoints and `sisyphus ctl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerDetail {
    pub name: String,
    pub sync_type: SyncType,
    pub unit_name: Option<String>,
    pub state: String,
    pub running: bool,
    pub stopping: bool,
    pub queued: bool,
    pub retrying: bool,
    pub result: bool,
    pub last_outcome: Option<Outcome>,
    pub last_exit_code: Option<i32>,
    pub last_invoke_time: DateTime<Utc>,
    pub last_finished: Option<DateTime<Utc>>,
    pub last_start_time: Option<DateTime<Utc>>,
    pub last_attempt_finished: Option<DateTime<Utc>>,
    pub last_duration_secs: f64,
    pub current_start_time: Option<DateTime<Utc>>,
    pub invocation_id: Option<String>,
    #[serde(default)]
    pub interval: String,
    pub interval_secs: u64,
    pub retry_limit: u32,
    #[serde(default)]
    pub retry_interval: String,
    pub retry_interval_secs: u64,
    pub current_attempt: u32,
    pub consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<DateTime<Utc>>,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub memory_bytes: u64,
    #[serde(default)]
    pub memory_anon_bytes: u64,
    pub memory_peak_bytes: u64,
    pub cpu_seconds: f64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub tasks_current: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stdout: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stderr: Vec<String>,
}

/// Detailed manager status returned by `GET /sisyphus/v1/admin/manager/detail`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagerDetail {
    pub running: bool,
    pub backend: Backend,
    #[serde(default)]
    pub interval: String,
    pub interval_secs: u64,
    pub concurrent_limit: usize,
    pub active_workers: usize,
    pub queued_workers: usize,
    pub retrying_workers: usize,
    pub total_workers: usize,
    pub pending_queue: Vec<String>,
    pub config_reload_timestamp: DateTime<Utc>,
    pub workers: BTreeMap<String, WorkerDetail>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReloadSummary {
    pub added: usize,
    pub updated: usize,
    pub draining: usize,
    pub total_workers: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("worker not found: {0:?}")]
    NotFound(String),

    #[error("worker {0:?} is disabled or external and cannot be controlled")]
    NotExecutable(String),

    #[error("worker {0:?} is already running")]
    AlreadyRunning(String),

    #[error("reload failed: {0}")]
    ReloadFailed(String),

    #[error("backend error: {0}")]
    Backend(String),
}

#[derive(Debug, Clone, Default)]
struct LiveRuntimeStats {
    running: bool,
    stopping: bool,
    start_time: Option<DateTime<Utc>>,
    memory_current: u64,
    memory_anon: u64,
    memory_peak: u64,
    cpu_usage_nsec: u64,
    io_read_bytes: u64,
    io_write_bytes: u64,
    tasks_current: u64,
}

/// Accounting inputs shared by local exits, durable records and systemd recovery.
struct AttemptCompletion<'a> {
    outcome: Outcome,
    exit_code: Option<i32>,
    start_time: Option<DateTime<Utc>>,
    finish_time: DateTime<Utc>,
    duration_ns: u64,
    invocation_id: &'a str,
}

impl<'a> AttemptCompletion<'a> {
    fn from_record(record: &RunRecord, invocation_id: &'a str) -> Self {
        Self {
            outcome: classify_outcome(
                &record.service_result,
                &record.exit_code,
                record.exit_status,
                record.outcome == Outcome::Canceled,
            ),
            exit_code: Some(record.exit_status),
            start_time: record.start_time,
            finish_time: record.finish_time,
            duration_ns: record.duration_ns,
            invocation_id,
        }
    }

    fn failed_start(
        started: DateTime<Utc>,
        exit_code: Option<i32>,
        invocation_id: &'a str,
    ) -> Self {
        Self {
            outcome: Outcome::Fail,
            exit_code,
            start_time: Some(started),
            finish_time: Utc::now(),
            duration_ns: 0,
            invocation_id,
        }
    }
}

/// Flat scheduling & runtime state for a single command repository.
#[derive(Debug, Clone)]
struct RepoEntry {
    name: String,
    // None for draining jobs: restore from checkpoint without persisting scripts or env.
    repo: Option<ResolvedRepo>,
    last_invoke_time: DateTime<Utc>,
    last_finished: Option<DateTime<Utc>>,
    result: bool,
    last_outcome: Option<Outcome>,
    last_exit_code: Option<i32>,
    last_start_time: Option<DateTime<Utc>>,
    last_attempt_finished: Option<DateTime<Utc>>,
    last_duration_ns: u64,
    cycle_start_time: Option<DateTime<Utc>>,
    consecutive_failures: u32,
    current_attempt: u32,
    next_retry_at: Option<DateTime<Utc>>,
    outstanding: Option<OutstandingLaunch>,
    consumed_invocations: Vec<String>,
    live: LiveRuntimeStats,
    stdout: Vec<String>,
    stderr: Vec<String>,
}

impl RepoEntry {
    fn from_config_and_checkpoint(
        name: String,
        repo: Option<ResolvedRepo>,
        ckpt: Option<&WorkerCheckpoint>,
        now: DateTime<Utc>,
    ) -> Self {
        let default_past = now - ChronoDuration::days(365);
        match ckpt {
            Some(c) => Self {
                name,
                repo,
                last_invoke_time: c.last_invoke_time,
                last_finished: c.last_finished.or(Some(c.last_invoke_time)),
                result: c.result.unwrap_or(true),
                last_outcome: c.last_outcome,
                last_exit_code: c.last_exit_code,
                last_start_time: c.last_start_time,
                last_attempt_finished: c.last_attempt_finished,
                last_duration_ns: c.last_duration_ns.unwrap_or(0),
                cycle_start_time: c.outstanding.as_ref().map(|o| o.requested_at),
                consecutive_failures: c.consecutive_failures,
                current_attempt: c.current_attempt,
                next_retry_at: c.next_retry_at,
                outstanding: c.outstanding.clone(),
                consumed_invocations: c.consumed_invocations.clone(),
                live: LiveRuntimeStats::default(),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            None => Self {
                name,
                repo,
                last_invoke_time: default_past,
                last_finished: Some(default_past),
                result: true,
                last_outcome: None,
                last_exit_code: None,
                last_start_time: None,
                last_attempt_finished: None,
                last_duration_ns: 0,
                cycle_start_time: None,
                consecutive_failures: 0,
                current_attempt: 0,
                next_retry_at: None,
                outstanding: None,
                consumed_invocations: Vec::new(),
                live: LiveRuntimeStats::default(),
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
        }
    }

    fn to_checkpoint(&self) -> WorkerCheckpoint {
        WorkerCheckpoint {
            last_invoke_time: self.last_invoke_time,
            last_finished: self.last_finished,
            result: Some(self.result),
            last_outcome: self.last_outcome,
            last_exit_code: self.last_exit_code,
            last_start_time: self.last_start_time,
            last_attempt_finished: self.last_attempt_finished,
            last_duration_ns: if self.last_duration_ns > 0 {
                Some(self.last_duration_ns)
            } else {
                None
            },
            consecutive_failures: self.consecutive_failures,
            current_attempt: self.current_attempt,
            next_retry_at: self.next_retry_at,
            outstanding: self.outstanding.clone(),
            consumed_invocations: self.consumed_invocations.clone(),
        }
    }

    fn adopt(&mut self, unit: &UnitState, now: DateTime<Utc>) {
        info!(worker = %self.name, unit = %unit.name, invocation_id = %unit.invocation_id,
            "adopted externally started systemd sync unit");
        let timeout = self.repo.as_ref().and_then(|r| r.sync.timeout);
        self.current_attempt = 1;
        self.cycle_start_time = Some(unit.start_time.unwrap_or(now));
        self.outstanding = Some(OutstandingLaunch::new(
            unit.start_time.unwrap_or(now),
            false,
            1,
            timeout,
        ));
        self.observe_unit(unit);
        self.next_retry_at = None;
    }

    /// Bind live stats and the attempt budget only to the same invocation.
    fn observe_unit(&mut self, unit: &UnitState) -> bool {
        // StartUnit acknowledges a queued job. Its first probe can still see
        // the previous invocation, including a lingering terminal unit.
        if !unit.is_live() || self.consumed_invocations.contains(&unit.invocation_id) {
            return false;
        }
        let out = self.outstanding.as_mut().expect("reserved launch");
        if let Some(expected) = &out.invocation_id
            && *expected != unit.invocation_id
        {
            self.live = LiveRuntimeStats::default();
            return false;
        }
        let mut dirty = out.missing_since.take().is_some();
        if out.invocation_id.is_none() && !unit.invocation_id.is_empty() {
            out.invocation_id = Some(unit.invocation_id.clone());
            dirty = true;
        }
        self.live = LiveRuntimeStats {
            running: unit.is_running(),
            stopping: unit.is_stopping(),
            start_time: unit.start_time,
            memory_current: unit.memory_current,
            memory_anon: unit.memory_anon,
            memory_peak: unit.memory_peak,
            cpu_usage_nsec: unit.cpu_usage_nsec,
            io_read_bytes: unit.io_read_bytes,
            io_write_bytes: unit.io_write_bytes,
            tasks_current: unit.tasks_current,
        };
        if unit.is_running()
            && out.invocation_id.is_some()
            && (unit.start_time.is_some() || unit.active_state != "activating")
        {
            let previous = out.deadline;
            out.observe_start(unit.start_time);
            dirty |= previous != out.deadline;
        }
        dirty
    }

    fn sync_interval(&self) -> SyncInterval {
        self.repo
            .as_ref()
            .and_then(|r| r.sync.interval.clone())
            .unwrap_or(SyncInterval::TimeSpan(DEFAULT_UNSPECIFIED_INTERVAL))
    }

    fn interval_secs(&self) -> u64 {
        self.sync_interval().fixed_interval_secs()
    }

    fn interval_secs_f64(&self) -> f64 {
        self.sync_interval().fixed_interval_secs_f64()
    }

    fn next_run_at(&self) -> Option<DateTime<Utc>> {
        self.sync_interval().next_run_after(self.last_invoke_time)
    }

    fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.sync_interval().is_due(self.last_invoke_time, now)
    }

    fn retry_limit(&self) -> u32 {
        self.repo
            .as_ref()
            .map_or(1, |r| r.sync.effective_max_attempts().max(1))
    }

    fn retry_interval(&self) -> TimeSpan {
        self.repo
            .as_ref()
            .map_or(TimeSpan::ZERO, |r| r.sync.effective_retry_interval())
    }

    fn retry_interval_secs(&self) -> u64 {
        self.retry_interval().as_secs()
    }
}

/// Snapshot of startup settings that are immutable across live config reloads.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ImmutableStartupConfig {
    backend: Backend,
    unit_template: String,
    log_level: LogLevel,
    stop_on_exit: bool,
    record_missing_grace: TimeSpan,
    slice: String,
    runs_dir: Option<PathBuf>,
    checkpoint: Option<PathBuf>,
    public_api_listen: Vec<String>,
    admin_api_listen: Vec<String>,
    admin_unix_socket: Option<PathBuf>,
    metrics_listen: Vec<String>,
}

impl ImmutableStartupConfig {
    fn from_config(cfg: &Config) -> Self {
        Self {
            backend: cfg.executor.backend,
            log_level: cfg.log_level,
            stop_on_exit: cfg.executor.systemd.stop_on_exit,
            record_missing_grace: cfg.executor.systemd.record_missing_grace,
            unit_template: cfg.executor.systemd.unit_template.clone(),
            slice: cfg.executor.systemd.slice.clone(),
            runs_dir: cfg.executor.systemd.runs_dir.clone(),
            checkpoint: cfg.scheduler.checkpoint.clone(),
            public_api_listen: cfg.api.public.listen.clone(),
            admin_api_listen: cfg.api.admin.listen.clone(),
            admin_unix_socket: cfg.api.admin.unix_socket.clone(),
            metrics_listen: cfg.metrics.listen.clone(),
        }
    }

    fn diff_warnings(&self, next: &Config) -> Vec<String> {
        let other = Self::from_config(next);
        let mut warnings = Vec::new();
        for (field, changed) in [
            ("log_level", self.log_level != other.log_level),
            (
                "executor.systemd.stop_on_exit",
                self.stop_on_exit != other.stop_on_exit,
            ),
            (
                "executor.systemd.record_missing_grace",
                self.record_missing_grace != other.record_missing_grace,
            ),
        ] {
            if changed {
                warnings.push(format!(
                    "ignoring reload change to {field} (restart required)"
                ));
            }
        }
        if self.backend != other.backend {
            warnings.push(format!(
                "ignoring reload change to executor.backend ({:?} -> {:?}; restart required)",
                self.backend, other.backend
            ));
        }
        if self.unit_template != other.unit_template {
            warnings.push(format!(
                "ignoring reload change to executor.systemd.unit_template ({:?} -> {:?}; restart required)",
                self.unit_template, other.unit_template
            ));
        }
        if self.slice != other.slice {
            warnings.push(format!(
                "ignoring reload change to executor.systemd.slice ({:?} -> {:?}; restart required)",
                self.slice, other.slice
            ));
        }
        if self.runs_dir != other.runs_dir {
            warnings.push(format!(
                "ignoring reload change to executor.systemd.runs_dir ({:?} -> {:?}; restart required)",
                self.runs_dir, other.runs_dir
            ));
        }
        if self.checkpoint != other.checkpoint {
            warnings.push(format!(
                "ignoring reload change to scheduler.checkpoint ({:?} -> {:?}; restart required)",
                self.checkpoint, other.checkpoint
            ));
        }
        if self.public_api_listen != other.public_api_listen
            || self.admin_api_listen != other.admin_api_listen
            || self.admin_unix_socket != other.admin_unix_socket
        {
            warnings.push(
                "ignoring reload change to api listener configuration (restart required)"
                    .to_owned(),
            );
        }
        if self.metrics_listen != other.metrics_listen {
            warnings.push(
                "ignoring reload change to metrics listener addresses (restart required)"
                    .to_owned(),
            );
        }
        warnings
    }
}

enum BackendRuntime {
    Systemd {
        client: Arc<dyn SystemdClient>,
        unit_template: String,
        runs_dir: PathBuf,
        stop_on_exit: bool,
        record_missing_grace: ChronoDuration,
    },
    Local {
        runner: LocalRunner,
        completion_rx: mpsc::UnboundedReceiver<LocalCompletion>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchOrigin {
    Manual,
    Restart { force: bool },
    Scheduled,
}

struct PendingLaunch {
    worker: String,
    origin: LaunchOrigin,
    attempt: u32,
}

// Use the 60-second average for stalls affecting all non-idle tasks.
// Ignore partial stalls ("some"), short spikes (avg10), and invalid samples.
fn scheduled_limit(limit: usize, psi: &str) -> usize {
    let avg = psi
        .lines()
        .find_map(|line| line.strip_prefix("full "))
        .and_then(|line| {
            line.split_whitespace()
                .find_map(|s| s.strip_prefix("avg60="))
        })
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| (0.0..=100.0).contains(v));
    match avg {
        Some(v) if v >= 40.0 => limit.min(2),
        Some(v) if v >= 20.0 => limit.min(4),
        _ => limit,
    }
}

fn next_pending_launch(
    queue: &VecDeque<PendingLaunch>,
    active: usize,
    scheduled_cap: usize,
) -> Option<&PendingLaunch> {
    queue.iter().find(|q| match q.origin {
        LaunchOrigin::Scheduled => active < scheduled_cap,
        LaunchOrigin::Manual => true,
        LaunchOrigin::Restart { .. } => false, // handled separately, including --force
    })
}

struct ManagerInner {
    running: bool,
    interval: TimeSpan,
    concurrent_limit: usize,
    checkpoint_path: Option<PathBuf>,
    checkpoint_pending: bool,
    config_reload_timestamp: DateTime<Utc>,
    /// Enabled non-external repos in deterministic config order.
    worker_order: Vec<String>,
    workers: HashMap<String, RepoEntry>,
    /// Enabled external repos (included in `/sisyphus/v1/manager/summary` unless `hidden = true`).
    external_repos: Vec<ResolvedRepo>,
    /// Removed or newly disabled repos that still have an active `OutstandingLaunch`.
    draining: HashMap<String, RepoEntry>,
    pending_queue: VecDeque<PendingLaunch>,
    backend: BackendRuntime,
}

#[derive(Debug, Clone, Default)]
struct ApiReadSnapshot {
    running: bool,
    backend: Backend,
    interval: String,
    interval_secs: u64,
    concurrent_limit: usize,
    config_reload_timestamp: DateTime<Utc>,
    pending_queue: Vec<String>,
    draining: usize,
    summary_workers: BTreeMap<String, WorkerStatusSimple>,
    external_visible: Vec<(String, Option<String>)>,
    details: BTreeMap<String, WorkerDetail>,
}

/// Flat, race-free sync scheduler supporting both systemd template units and legacy local execution.
pub struct Manager {
    inner: Mutex<ManagerInner>,
    metrics_snapshot: Arc<RwLock<ManagerMetricsSnapshot>>,
    api_snapshot: Arc<RwLock<ApiReadSnapshot>>,
    metrics: SisyphusMetrics,
    config_paths: Vec<PathBuf>,
    cli_overrides: CliOverrides,
    startup_immutable: ImmutableStartupConfig,
    wake_tx: mpsc::Sender<()>,
    wake_rx: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Manager {
    /// Creates a `Manager` configured for the `systemd` backend using `client`.
    pub fn new_systemd(
        config: Config,
        config_paths: Vec<PathBuf>,
        cli_overrides: CliOverrides,
        client: Arc<dyn SystemdClient>,
    ) -> Result<Arc<Self>, String> {
        if config.scheduler.checkpoint.is_none() {
            return Err("scheduler.checkpoint is required for the systemd backend".to_owned());
        }
        let runs_dir = config
            .executor
            .systemd
            .runs_dir
            .clone()
            .ok_or_else(|| "runs_dir is required for systemd backend".to_owned())?;
        let unit_template = config.executor.systemd.unit_template.clone();
        let stop_on_exit = config.executor.systemd.stop_on_exit;
        let record_missing_grace = config
            .executor
            .systemd
            .record_missing_grace
            .to_chrono_duration();

        let (wake_tx, wake_rx) = mpsc::channel(64);
        let backend = BackendRuntime::Systemd {
            client,
            unit_template,
            runs_dir,
            stop_on_exit,
            record_missing_grace,
        };
        Self::build(
            config,
            config_paths,
            cli_overrides,
            backend,
            wake_tx,
            wake_rx,
        )
    }

    /// Creates a `Manager` configured for the isolated legacy `local` backend.
    pub fn new_local(
        config: Config,
        config_paths: Vec<PathBuf>,
        cli_overrides: CliOverrides,
    ) -> Arc<Self> {
        // Preserve the infallible CLI entry point, but never silently discard state.
        Self::try_new_local(config, config_paths, cli_overrides)
            .unwrap_or_else(|err| panic!("cannot initialize local manager: {err}"))
    }

    pub fn try_new_local(
        config: Config,
        config_paths: Vec<PathBuf>,
        cli_overrides: CliOverrides,
    ) -> Result<Arc<Self>, String> {
        let (wake_tx, wake_rx) = mpsc::channel(64);
        let (completion_tx, completion_rx) = mpsc::unbounded_channel();
        let runner = LocalRunner::new(completion_tx, wake_tx.clone());
        let backend = BackendRuntime::Local {
            runner,
            completion_rx,
        };
        Self::build(
            config,
            config_paths,
            cli_overrides,
            backend,
            wake_tx,
            wake_rx,
        )
    }

    fn build(
        config: Config,
        config_paths: Vec<PathBuf>,
        cli_overrides: CliOverrides,
        backend: BackendRuntime,
        wake_tx: mpsc::Sender<()>,
        wake_rx: mpsc::Receiver<()>,
    ) -> Result<Arc<Self>, String> {
        let now = Utc::now();
        let startup_immutable = ImmutableStartupConfig::from_config(&config);

        let mut saved = config
            .scheduler
            .checkpoint
            .as_deref()
            .map(load_checkpoint)
            .transpose()
            .map_err(|err| format!("failed to load checkpoint: {err}"))?
            .flatten()
            .unwrap_or_default()
            .worker_info;

        let mut worker_order = Vec::new();
        let mut workers = HashMap::new();
        let mut external_repos = Vec::new();

        for repo in config.repos {
            match repo.sync.sync_type {
                SyncType::External => external_repos.push(repo),
                SyncType::Command => {
                    if !repo.sync.enabled {
                        continue;
                    }
                    let name = repo.name.clone();
                    worker_order.push(name.clone());
                    let mut ckpt = saved.remove(&name);
                    if matches!(backend, BackendRuntime::Local { .. })
                        && let Some(c) = &mut ckpt
                    {
                        // Local child handles cannot be adopted by a new process.
                        if c.outstanding.take().is_some() {
                            c.current_attempt = 0;
                            c.last_outcome = Some(Outcome::Unknown);
                        }
                    }
                    workers.insert(
                        name.clone(),
                        RepoEntry::from_config_and_checkpoint(name, Some(repo), ckpt.as_ref(), now),
                    );
                }
            }
        }

        // Both old and new checkpoints store draining reservations in worker_info.
        // A restart can coincide with a catalog change, even without a prior reload.
        let mut draining = HashMap::new();
        if matches!(backend, BackendRuntime::Systemd { .. }) {
            for (name, ckpt) in saved {
                if ckpt.outstanding.is_some() {
                    unit_name(&startup_immutable.unit_template, &name)
                        .map_err(|e| e.to_string())?;
                    draining.insert(
                        name.clone(),
                        RepoEntry::from_config_and_checkpoint(name, None, Some(&ckpt), now),
                    );
                }
            }
        }

        let metrics_snapshot = Arc::new(RwLock::new(ManagerMetricsSnapshot::default()));
        let api_snapshot = Arc::new(RwLock::new(ApiReadSnapshot::default()));
        let metrics = SisyphusMetrics::new(metrics_snapshot.clone());
        metrics.init_workers(workers.keys().chain(draining.keys()).map(String::as_str));

        let inner = ManagerInner {
            running: true,
            interval: config.scheduler.poll_interval,
            concurrent_limit: config.scheduler.concurrent_limit,
            checkpoint_path: config.scheduler.checkpoint,
            checkpoint_pending: false,
            config_reload_timestamp: now,
            worker_order,
            workers,
            external_repos,
            draining,
            pending_queue: VecDeque::new(),
            backend,
        };

        let mgr = Arc::new(Self {
            inner: Mutex::new(inner),
            metrics_snapshot,
            api_snapshot,
            metrics,
            config_paths,
            cli_overrides,
            startup_immutable,
            wake_tx,
            wake_rx: Mutex::new(Some(wake_rx)),
        });

        {
            let guard = mgr.inner.try_lock().expect("fresh manager mutex");
            mgr.refresh_snapshots_locked(&guard);
        }

        Ok(mgr)
    }

    pub fn metrics(&self) -> &SisyphusMetrics {
        &self.metrics
    }

    /// Lock-free read of public summary (`GET /sisyphus/v1/manager/summary`).
    ///
    /// Includes enabled non-hidden `external` repos with `Idle: true, Result: true, LastFinished: now`
    /// (matching Go `ExternalWorker.GetStatus()`), and omits `disabled = true` and `hidden = true`.
    pub fn summary(&self) -> ManagerStatusSummary {
        let snap = self
            .api_snapshot
            .read()
            .expect("api snapshot rwlock poisoned");
        let mut worker_status = snap.summary_workers.clone();
        let now = Utc::now();
        for (ext_name, redirect_target) in &snap.external_visible {
            worker_status.insert(
                ext_name.clone(),
                WorkerStatusSimple {
                    result: true,
                    last_finished: now,
                    idle: true,
                    state: "idle".to_owned(),
                    last_outcome: Some(Outcome::Success),
                    current_start_time: None,
                    last_attempt_finished: Some(now),
                    consecutive_failures: 0,
                    next_retry_at: None,
                    redirect_target: redirect_target.clone(),
                },
            );
        }
        ManagerStatusSummary {
            running: snap.running,
            worker_status,
        }
    }

    /// Lock-free read of full admin manager details.
    pub fn detail(&self) -> ManagerDetail {
        let snap = self
            .api_snapshot
            .read()
            .expect("api snapshot rwlock poisoned");
        let active_workers = snap
            .details
            .values()
            .filter(|w| w.running || w.stopping)
            .count()
            + snap.draining;
        let queued_workers = snap.pending_queue.len();
        let retrying_workers = snap.details.values().filter(|w| w.retrying).count();
        let total_workers = snap.details.len();

        ManagerDetail {
            running: snap.running,
            backend: snap.backend,
            interval: snap.interval.clone(),
            interval_secs: snap.interval_secs,
            concurrent_limit: snap.concurrent_limit,
            active_workers,
            queued_workers,
            retrying_workers,
            total_workers,
            pending_queue: snap.pending_queue.clone(),
            config_reload_timestamp: snap.config_reload_timestamp,
            workers: snap.details.clone(),
        }
    }

    pub fn list_workers(&self) -> Vec<WorkerDetail> {
        let snap = self
            .api_snapshot
            .read()
            .expect("api snapshot rwlock poisoned");
        snap.details.values().cloned().collect()
    }

    pub fn get_worker(&self, name: &str) -> Option<WorkerDetail> {
        let snap = self
            .api_snapshot
            .read()
            .expect("api snapshot rwlock poisoned");
        snap.details.get(name).cloned()
    }

    /// Runs a single deterministic reconciliation & scheduling cycle.
    pub async fn reconcile_once(&self) -> Result<(), String> {
        let mut inner = self.inner.lock().await;
        let dirty = self.reconcile_locked(&mut inner).await?;
        if dirty || inner.checkpoint_pending {
            self.flush_checkpoint_locked(&mut inner)?;
        }
        self.refresh_snapshots_locked(&inner);
        Ok(())
    }

    /// Main scheduler event loop driven by systemd signals (or local completion events)
    /// plus a periodic `interval` safety-net timer.
    pub async fn run(self: &Arc<Self>, mut shutdown_rx: watch::Receiver<bool>) {
        // Perform initial reconciliation immediately so running units & finished-while-down
        // records are adopted before serving traffic / scheduling new runs.
        if let Err(err) = self.reconcile_once().await {
            error!(error = %err, "initial reconcile failed");
        }

        let mut wake_rx = self
            .wake_rx
            .lock()
            .await
            .take()
            .expect("Manager::run may only be called once");

        // Keep the subscription future alive across ticks; no reconnect sleeps
        // or broker handshakes under the manager mutex.
        let signals = self.follow_systemd_signals();
        tokio::pin!(signals);
        let mut period = self.inner.lock().await.interval.as_duration();
        let mut ticker = poll_timer(period);
        while !*shutdown_rx.borrow() {
            let deadline_wait = {
                let inner = self.inner.lock().await;
                let next_period = inner.interval.as_duration();
                if next_period != period {
                    period = next_period;
                    ticker = poll_timer(period);
                }
                let now = Utc::now();
                inner
                    .workers
                    .values()
                    .chain(inner.draining.values())
                    .filter(|entry| entry.live.running)
                    .filter_map(|entry| entry.outstanding.as_ref())
                    .filter(|out| out.reason().is_none())
                    .filter_map(|out| out.deadline)
                    // A slow activation or fsync may have already passed the
                    // deadline. Wake promptly without spinning on backend errors.
                    .map(|deadline| {
                        (deadline - now)
                            .to_std()
                            .unwrap_or(Duration::from_millis(100))
                    })
                    .min()
            };
            tokio::select! {
                _ = &mut signals => unreachable!("signal loop does not terminate"),
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() { break; }
                    continue;
                },
                _ = ticker.tick() => {},
                Some(()) = wake_rx.recv() => {},
                _ = async {
                    match deadline_wait {
                        Some(delay) => tokio::time::sleep(delay).await,
                        None => std::future::pending().await,
                    }
                } => {},
            }
            if let Err(err) = self.reconcile_once().await {
                error!(error = %err, "reconcile failed");
            }
        }

        self.shutdown().await;
    }

    async fn follow_systemd_signals(&self) {
        let subscription = {
            let inner = self.inner.lock().await;
            match &inner.backend {
                BackendRuntime::Systemd {
                    client,
                    unit_template,
                    ..
                } => Some((
                    client.clone(),
                    unit_list_pattern(unit_template).expect("validated template"),
                )),
                BackendRuntime::Local { .. } => None,
            }
        };
        let Some((client, pattern)) = subscription else {
            return std::future::pending().await;
        };
        let mut delay = Duration::from_secs(1);
        loop {
            match tokio::time::timeout(Duration::from_secs(10), client.subscribe(&pattern)).await {
                Ok(Ok(mut rx)) => {
                    // Re-list after attaching, including events lost during downtime.
                    let _ = self.wake_tx.try_send(());
                    while rx.recv().await.is_some() {
                        delay = Duration::from_secs(1);
                        let _ = self.wake_tx.try_send(());
                    }
                    warn!(?delay, "systemd subscriber closed; reconnecting");
                }
                Ok(Err(err)) => warn!(%err, ?delay, "systemd subscribe failed; retrying"),
                Err(_) => warn!(?delay, "systemd subscribe timed out; retrying"),
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(30));
        }
    }

    /// Graceful shutdown: flushes checkpoint and stops active jobs ONLY if `stop_on_exit`
    /// is enabled (or in `local` mode where child processes cannot outlive the parent).
    pub async fn shutdown(&self) {
        let mut inner = self.inner.lock().await;
        info!("shutting down Sisyphus manager");
        inner.running = false;
        if !matches!(
            &inner.backend,
            BackendRuntime::Systemd {
                stop_on_exit: false,
                ..
            }
        ) {
            let state = &mut *inner;
            for entry in state
                .workers
                .values_mut()
                .chain(state.draining.values_mut())
            {
                if let Some(out) = &mut entry.outstanding {
                    out.request_stop(StopReason::Shutdown);
                }
            }
            if let Err(err) = self.stop_requested_locked(&mut inner).await {
                error!(%err, "failed to stop workers during shutdown");
            }
            if let BackendRuntime::Local { runner, .. } = &inner.backend {
                runner.stop_all();
                // Keep the runtime alive for group escalation and child reaping.
                let drain = async {
                    while active_count_locked(&inner) > 0 {
                        let BackendRuntime::Local { completion_rx, .. } = &mut inner.backend else {
                            unreachable!()
                        };
                        let Some(comp) = completion_rx.recv().await else {
                            break;
                        };
                        self.apply_local_completion(&mut inner, comp);
                    }
                };
                if tokio::time::timeout(Duration::from_secs(5), drain)
                    .await
                    .is_err()
                {
                    warn!("timed out waiting for local workers to stop");
                }
            }
        }
        if let Err(err) = self.flush_checkpoint_locked(&mut inner) {
            error!(%err, "shutdown checkpoint failed");
        }
        self.refresh_snapshots_locked(&inner);
    }

    pub async fn pause(&self) {
        let mut inner = self.inner.lock().await;
        inner.running = false;
        info!("manager paused");
        self.refresh_snapshots_locked(&inner);
    }

    pub async fn resume(&self) {
        let mut inner = self.inner.lock().await;
        inner.running = true;
        info!("manager resumed");
        self.refresh_snapshots_locked(&inner);
        let _ = self.wake_tx.try_send(());
    }

    pub async fn trigger_worker(
        &self,
        name: &str,
        force: bool,
    ) -> Result<WorkerDetail, ControlError> {
        let mut inner = self.inner.lock().await;
        if inner.external_repos.iter().any(|r| r.name == name) {
            return Err(ControlError::NotExecutable(name.to_owned()));
        }
        let Some(entry) = inner.workers.get(name) else {
            return Err(ControlError::NotFound(name.to_owned()));
        };
        if entry.outstanding.is_some() {
            return Err(ControlError::AlreadyRunning(name.to_owned()));
        }

        let active = active_count_locked(&inner);
        if !force && active >= inner.concurrent_limit {
            // Queue at front so manual trigger runs next when a slot opens.
            inner.pending_queue.retain(|q| q.worker != name);
            inner.pending_queue.push_front(PendingLaunch {
                worker: name.to_owned(),
                origin: LaunchOrigin::Manual,
                attempt: 1,
            });
            self.refresh_snapshots_locked(&inner);
            return Ok(build_worker_detail(&inner, name));
        }

        // Remove if already queued.
        inner.pending_queue.retain(|q| q.worker != name);
        let now = Utc::now();
        self.launch_worker_locked(&mut inner, name, false, 1, now)
            .await
            .map_err(ControlError::Backend)?;
        self.flush_checkpoint_locked(&mut inner)
            .map_err(ControlError::Backend)?;
        let _ = self.wake_tx.try_send(());
        self.refresh_snapshots_locked(&inner);
        Ok(build_worker_detail(&inner, name))
    }

    pub async fn stop_worker(&self, name: &str) -> Result<WorkerDetail, ControlError> {
        let mut inner = self.inner.lock().await;
        if inner.external_repos.iter().any(|r| r.name == name) {
            return Err(ControlError::NotExecutable(name.to_owned()));
        }
        if !inner.workers.contains_key(name) && !inner.draining.contains_key(name) {
            return Err(ControlError::NotFound(name.to_owned()));
        }

        inner.pending_queue.retain(|q| q.worker != name);
        let has_outstanding = {
            let entry = entry_mut(&mut inner, name).expect("checked existence");
            entry.next_retry_at = None;
            entry.current_attempt = 0;
            if let Some(out) = entry.outstanding.as_mut() {
                out.request_stop(StopReason::Operator);
                true
            } else {
                false
            }
        };

        let before_stop = build_worker_detail(&inner, name);
        self.flush_checkpoint_locked(&mut inner)
            .map_err(ControlError::Backend)?;
        if has_outstanding {
            self.stop_invocation_locked(&inner, name)
                .await
                .map_err(ControlError::Backend)?;
            // Reconcile immediately so stopped state / runlog is observed promptly.
            let dirty = self
                .reconcile_locked(&mut inner)
                .await
                .map_err(ControlError::Backend)?;
            if dirty {
                self.flush_checkpoint_locked(&mut inner)
                    .map_err(ControlError::Backend)?;
            }
        }

        self.refresh_snapshots_locked(&inner);
        Ok(
            if inner.workers.contains_key(name) || inner.draining.contains_key(name) {
                build_worker_detail(&inner, name)
            } else {
                before_stop
            },
        )
    }

    pub async fn restart_worker(
        &self,
        name: &str,
        force: bool,
    ) -> Result<WorkerDetail, ControlError> {
        self.stop_worker(name).await?;
        // StopUnit only enqueues the stop. Queue the new manual attempt if the
        // old one is still draining instead of returning AlreadyRunning.
        let mut inner = self.inner.lock().await;
        if let Some(out) = inner
            .workers
            .get(name)
            .and_then(|entry| entry.outstanding.as_ref())
        {
            if out.reason().is_some() {
                inner.pending_queue.retain(|q| q.worker != name);
                inner.pending_queue.push_front(PendingLaunch {
                    worker: name.to_owned(),
                    origin: LaunchOrigin::Restart { force },
                    attempt: 1,
                });
                self.refresh_snapshots_locked(&inner);
            }
            // If a replacement is already running, never start a third copy.
            return Ok(build_worker_detail(&inner, name));
        }
        drop(inner);
        self.trigger_worker(name, force).await
    }

    /// Reloads configuration from `self.config_paths`, re-applying startup [`CliOverrides`]
    /// so host CLI flags are never clobbered by defaults inside KDL configs.
    pub async fn reload_from_file(&self) -> Result<ReloadSummary, ControlError> {
        if self.config_paths.is_empty() {
            return Err(ControlError::ReloadFailed(
                "manager was constructed without config paths".to_owned(),
            ));
        }
        let new_cfg = Config::load_files(&self.config_paths, &self.cli_overrides)
            .map_err(|err| ControlError::ReloadFailed(err.to_string()))?;
        self.reload_config(new_cfg).await
    }

    /// Applies a validated new [`Config`], preserving runtime state for kept repos,
    /// draining active removed/disabled repos, and warning on immutable startup fields.
    pub async fn reload_config(&self, new_cfg: Config) -> Result<ReloadSummary, ControlError> {
        let warnings = self.startup_immutable.diff_warnings(&new_cfg);
        for w in &warnings {
            warn!("{w}");
        }

        let mut inner = self.inner.lock().await;
        let now = Utc::now();

        let mut old_workers = std::mem::take(&mut inner.workers);
        let mut new_order = Vec::new();
        let mut new_workers = HashMap::new();
        let mut new_external = Vec::new();

        let mut added = 0usize;
        let mut updated = 0usize;

        for repo in new_cfg.repos {
            match repo.sync.sync_type {
                SyncType::External => new_external.push(repo),
                SyncType::Command => {
                    if !repo.sync.enabled {
                        continue;
                    }
                    let name = repo.name.clone();
                    new_order.push(name.clone());
                    if let Some(mut existing) = old_workers.remove(&name) {
                        existing.repo = Some(repo);
                        updated += 1;
                        new_workers.insert(name, existing);
                    } else if let Some(mut draining_entry) = inner.draining.remove(&name) {
                        draining_entry.repo = Some(repo);
                        updated += 1;
                        new_workers.insert(name, draining_entry);
                    } else {
                        added += 1;
                        new_workers.insert(
                            name.clone(),
                            RepoEntry::from_config_and_checkpoint(name, Some(repo), None, now),
                        );
                    }
                }
            }
        }

        // Move any removed/disabled active repos to draining without interrupting them.
        for (name, mut entry) in old_workers {
            if entry.outstanding.is_some() {
                info!(worker = %name, "draining active removed/disabled worker");
                entry.repo = None;
                inner.draining.insert(name, entry);
            } else {
                self.metrics.remove_worker(&name);
            }
        }

        // Filter pending queue to only keep active configured workers.
        inner
            .pending_queue
            .retain(|q| new_workers.contains_key(&q.worker));

        inner.interval = new_cfg.scheduler.poll_interval;
        inner.concurrent_limit = new_cfg.scheduler.concurrent_limit;
        inner.config_reload_timestamp = now;
        inner.worker_order = new_order;
        inner.workers = new_workers;
        inner.external_repos = new_external;

        // Pre-initialize missing-record counter to 0 for all current workers.
        self.metrics
            .init_workers(inner.worker_order.iter().map(String::as_str));

        self.flush_checkpoint_locked(&mut inner)
            .map_err(ControlError::Backend)?;
        self.refresh_snapshots_locked(&inner);

        let summary = ReloadSummary {
            added,
            updated,
            draining: inner.draining.len(),
            total_workers: inner.workers.len(),
            warnings,
        };
        info!(
            added = summary.added,
            updated = summary.updated,
            draining = summary.draining,
            total = summary.total_workers,
            "reloaded Sisyphus configuration"
        );
        let _ = self.wake_tx.try_send(());
        Ok(summary)
    }

    async fn reconcile_locked(&self, inner: &mut ManagerInner) -> Result<bool, String> {
        let is_systemd = matches!(inner.backend, BackendRuntime::Systemd { .. });
        if is_systemd {
            self.reconcile_systemd_locked(inner).await
        } else {
            self.reconcile_local_locked(inner).await
        }
    }

    async fn reconcile_local_locked(&self, inner: &mut ManagerInner) -> Result<bool, String> {
        let mut dirty = false;
        let now = Utc::now();

        // Drain all completed local child processes.
        let mut completions = Vec::new();
        if let BackendRuntime::Local { completion_rx, .. } = &mut inner.backend {
            while let Ok(comp) = completion_rx.try_recv() {
                completions.push(comp);
            }
        }

        for comp in completions {
            self.apply_local_completion(inner, comp);
            dirty = true;
        }
        self.enforce_deadlines_locked(inner).await?;
        dirty |= self.schedule_due_locked(inner, now).await?;
        dirty |= self.prune_draining(inner);
        Ok(dirty)
    }

    fn apply_local_completion(&self, inner: &mut ManagerInner, comp: LocalCompletion) {
        let Some(entry) = entry_mut(inner, &comp.worker) else {
            return;
        };
        if entry
            .outstanding
            .as_ref()
            .and_then(|out| out.invocation_id.as_ref())
            != Some(&comp.invocation_id)
        {
            return;
        }
        let out = entry.outstanding.take().expect("matching local invocation");
        entry.stdout = comp.stdout;
        entry.stderr = comp.stderr;
        self.apply_completion(
            entry,
            &out,
            AttemptCompletion {
                outcome: comp.outcome,
                exit_code: Some(comp.exit_status),
                start_time: Some(comp.start_time),
                finish_time: comp.finish_time,
                duration_ns: comp.duration_ns,
                invocation_id: &comp.invocation_id,
            },
            Utc::now(),
        );
    }

    fn prune_draining(&self, inner: &mut ManagerInner) -> bool {
        let before = inner.draining.len();
        inner.draining.retain(|name, entry| {
            if entry.outstanding.is_some() {
                return true;
            }
            self.metrics.remove_worker(name);
            false
        });
        inner.draining.len() != before
    }

    async fn enforce_deadlines_locked(&self, inner: &mut ManagerInner) -> Result<(), String> {
        let now = Utc::now();
        for entry in inner
            .workers
            .values_mut()
            .chain(inner.draining.values_mut())
        {
            if let Some(out) = &mut entry.outstanding
                && entry.live.running
                && out.deadline.is_some_and(|d| d <= now)
                && out.reason().is_none()
            {
                warn!(worker = %entry.name, invocation = ?out.invocation_id, "attempt deadline expired");
                out.request_stop(StopReason::Timeout);
            }
        }
        self.stop_requested_locked(inner).await
    }

    // Replaying persisted intent also covers crashes between fsync and StopUnit.
    async fn stop_requested_locked(&self, inner: &mut ManagerInner) -> Result<(), String> {
        let names: Vec<_> = inner
            .workers
            .values()
            .chain(inner.draining.values())
            .filter(|entry| {
                !entry.live.stopping
                    && entry
                        .outstanding
                        .as_ref()
                        .is_some_and(|out| out.reason().is_some())
            })
            .map(|entry| entry.name.clone())
            .collect();
        if names.is_empty() {
            return Ok(());
        }
        self.flush_checkpoint_locked(inner)?;
        for name in names {
            if let Err(err) = self.stop_invocation_locked(inner, &name).await {
                warn!(worker = %name, %err, "stop request failed; will retry on reconcile");
            }
        }
        Ok(())
    }

    async fn stop_invocation_locked(&self, inner: &ManagerInner, name: &str) -> Result<(), String> {
        match &inner.backend {
            BackendRuntime::Systemd {
                client,
                unit_template,
                ..
            } => {
                let unit = unit_name(unit_template, name).map_err(|e| e.to_string())?;
                let expected = inner
                    .workers
                    .get(name)
                    .or_else(|| inner.draining.get(name))
                    .and_then(|entry| entry.outstanding.as_ref())
                    .and_then(|out| out.invocation_id.as_ref());
                // StopUnit takes a name, not an invocation id. Recheck immediately
                // before issuing it, never stop an unknown or replaced invocation.
                if let Some(state) = client
                    .get_unit_state(&unit)
                    .await
                    .map_err(|e| e.to_string())?
                    && state.is_running()
                    && (!state.job_pending || state.active_state == "activating")
                    && !state.invocation_id.is_empty()
                    && Some(&state.invocation_id) == expected
                {
                    client.stop_unit(&unit).await.map_err(|e| e.to_string())?;
                }
            }
            BackendRuntime::Local { runner, .. } => {
                runner.stop(name);
            }
        }
        Ok(())
    }

    /// Reconcile completions before enforcing deadlines or admitting new jobs.
    /// 1. `list_units_by_pattern` FIRST (derive live state, bind InvocationID, adopt external starts)
    /// 2. `runlog::load_pending` SECOND (deduplicate, guard mismatched invocations, record metrics, flush checkpoint then unlink)
    /// 3. Missing-record fallback & grace-period recovery for `Outstanding` absent from live units
    /// 4. Persist stop intent for expired attempts, then schedule due retries and idle repos.
    /// 5. Prune finished draining repos
    async fn reconcile_systemd_locked(&self, inner: &mut ManagerInner) -> Result<bool, String> {
        let (client, unit_template, runs_dir, record_missing_grace) = match &inner.backend {
            BackendRuntime::Systemd {
                client,
                unit_template,
                runs_dir,
                record_missing_grace,
                ..
            } => (
                client.clone(),
                unit_template.clone(),
                runs_dir.clone(),
                *record_missing_grace,
            ),
            BackendRuntime::Local { .. } => unreachable!(),
        };

        let mut dirty = false;
        let now = Utc::now();

        // --- STEP 1: list_units_by_pattern FIRST ---
        let pattern = unit_list_pattern(&unit_template).map_err(|e| e.to_string())?;
        let listed = client
            .list_units_by_pattern(&pattern)
            .await
            .map_err(|e| e.to_string())?;

        let mut live_units: HashMap<String, UnitState> = HashMap::new();
        for unit in listed {
            if !unit.is_live() {
                continue;
            }
            match repo_from_unit_name(&unit_template, &unit.name) {
                Ok(repo_name) => {
                    live_units.insert(repo_name, unit);
                }
                Err(err) => {
                    warn!(unit = %unit.name, error = %err, "ignoring systemd unit with undecodable instance");
                }
            }
        }

        // Apply live state to configured and draining repos; adopt external starts.
        for (name, entry) in inner.workers.iter_mut().chain(inner.draining.iter_mut()) {
            if let Some(unit) = live_units.get(name) {
                let already_consumed = !unit.invocation_id.is_empty()
                    && entry.consumed_invocations.contains(&unit.invocation_id);
                if already_consumed {
                    debug!(
                        worker = %name,
                        unit = %unit.name,
                        invocation_id = %unit.invocation_id,
                        active_state = %unit.active_state,
                        "ignoring lingering systemd unit for already-consumed invocation"
                    );
                    entry.live = LiveRuntimeStats::default();
                    continue;
                }

                if entry.outstanding.is_some() {
                    dirty |= entry.observe_unit(unit);
                } else if unit.is_stopping() {
                    // Never adopt a unit that is already deactivating (for example, while
                    // ExecStopPost / cgroup teardown finishes). If it writes a RunRecord,
                    // Step 2 (`RecordMatch::Untracked`) still ingests the completion.
                    debug!(
                        worker = %name,
                        unit = %unit.name,
                        invocation_id = %unit.invocation_id,
                        "skipping adoption of deactivating systemd sync unit"
                    );
                    entry.live = LiveRuntimeStats::default();
                } else {
                    entry.adopt(unit, now);
                    dirty = true;
                }
            } else {
                entry.live = LiveRuntimeStats::default();
            }
        }
        // An external start supersedes a queued launch. A restart is the one
        // exception: it waits for the stopped invocation's completion.
        inner.pending_queue.retain(|queued| {
            inner.workers.get(&queued.worker).is_some_and(|entry| {
                entry.outstanding.as_ref().is_none_or(|out| {
                    matches!(queued.origin, LaunchOrigin::Restart { .. }) && out.reason().is_some()
                })
            })
        });

        // --- STEP 2: runlog::load_pending SECOND ---
        let mut pending = load_pending(&runs_dir).map_err(|e| e.to_string())?;
        // A live *different* invocation proves the previous one has ended.
        // Prefer its real record (even if a newer one sorted ahead of it).
        // Otherwise account for the missing exit now, not after the replacement
        // disappears. Never transfer a deadline or stop intent between IDs.
        for (name, unit) in &live_units {
            let Some(entry) = entry_mut(inner, name) else {
                continue;
            };
            let Some(previous) = entry
                .outstanding
                .as_ref()
                .and_then(|out| out.invocation_id.as_ref())
            else {
                continue;
            };
            if unit.invocation_id.is_empty()
                || *previous == unit.invocation_id
                || entry.consumed_invocations.contains(&unit.invocation_id)
            {
                continue;
            }
            if let Some(index) = pending
                .iter()
                .position(|p| p.record.worker == *name && p.record.invocation_id == *previous)
            {
                self.process_pending_record(inner, &live_units, pending.remove(index), now)?;
            } else {
                warn!(worker = %name, invocation = %previous, "unit replaced without a completion record");
                self.recover_missing_attempt(entry, None, now);
                entry.adopt(unit, now);
            }
            dirty = true;
        }
        for item in pending {
            dirty |= self.process_pending_record(inner, &live_units, item, now)?;
        }

        // --- STEP 3: Missing-record fallback & recovery for Outstanding absent from live units ---
        let missing_candidates: Vec<String> = inner
            .workers
            .iter()
            .chain(inner.draining.iter())
            .filter(|(_, e)| e.outstanding.is_some() && !e.live.running && !e.live.stopping)
            .map(|(name, _)| name.clone())
            .collect();

        for name in missing_candidates {
            let Ok(unit) = unit_name(&unit_template, &name) else {
                continue;
            };
            let probed = match client.get_unit_state(&unit).await {
                Ok(state) => state,
                Err(err) => {
                    warn!(worker = %name, unit = %unit, error = %err, "get_unit_state probe failed");
                    continue;
                }
            };

            let entry = entry_mut(inner, &name).expect("candidate exists");
            if let Some(st) = &probed {
                if st.is_live() && !entry.consumed_invocations.contains(&st.invocation_id) {
                    // A start between the list and this probe can be a replacement.
                    // Re-list before resolving the old attempt, just as above.
                    dirty |= entry.observe_unit(st);
                    if !entry.live.running && !entry.live.stopping && !st.invocation_id.is_empty() {
                        let _ = self.wake_tx.try_send(());
                    }
                    continue;
                }
                // A newly enqueued start can spend longer than record_missing_grace
                // waiting for dependencies, while the unit still looks inactive.
                if st.job_pending {
                    let out = entry.outstanding.as_mut().expect("candidate outstanding");
                    dirty |= out.missing_since.take().is_some();
                    continue;
                }
            }

            let out = entry.outstanding.as_mut().expect("candidate outstanding");
            let terminal = probed.as_ref().filter(|st| {
                st.is_terminal()
                    && !st.invocation_id.is_empty()
                    && !entry.consumed_invocations.contains(&st.invocation_id)
                    && match &out.invocation_id {
                        Some(id) => id == &st.invocation_id,
                        None => st.exit_time.is_some_and(|t| t >= out.requested_at),
                    }
            });
            if terminal.is_none() {
                dirty |= out.missing_since.is_none();
                let since = *out.missing_since.get_or_insert(now);
                if now - since < record_missing_grace {
                    continue;
                }
            }

            // ExecStopPost may have finished writing during the probe. Never
            // synthesize an outcome if the final read failed or found the exit.
            for item in load_pending(&runs_dir).map_err(|e| e.to_string())? {
                if item.record.worker == name {
                    dirty |= self.process_pending_record(inner, &live_units, item, now)?;
                }
            }
            let entry = entry_mut(inner, &name).expect("candidate exists");
            if entry.outstanding.is_none() || entry.live.running || entry.live.stopping {
                continue;
            }
            warn!(worker = %name, terminal = terminal.is_some(), "recovering missing runlog record");
            self.recover_missing_attempt(entry, terminal, now);
            self.flush_checkpoint_locked(inner)?;
            dirty = false;
        }

        self.enforce_deadlines_locked(inner).await?;
        dirty |= self.schedule_due_locked(inner, Utc::now()).await?;
        dirty |= self.prune_draining(inner);
        Ok(dirty)
    }

    fn recover_missing_attempt(
        &self,
        entry: &mut RepoEntry,
        terminal: Option<&UnitState>,
        now: DateTime<Utc>,
    ) {
        self.metrics.inc_record_missing(&entry.name);
        let out = entry.outstanding.take().expect("missing attempt");
        let start = terminal
            .and_then(|st| st.start_time)
            .unwrap_or(out.requested_at);
        let finish = terminal.and_then(|st| st.exit_time).unwrap_or(now);
        let completion = AttemptCompletion {
            outcome: terminal.map_or(Outcome::Unknown, |st| {
                classify_outcome(&st.result, &st.exec_main_code, st.exec_main_status, false)
            }),
            exit_code: terminal.map(|st| st.exec_main_status),
            start_time: Some(start),
            finish_time: finish,
            duration_ns: (finish - start)
                .num_nanoseconds()
                .and_then(|ns| u64::try_from(ns).ok())
                .unwrap_or(0),
            invocation_id: terminal
                .map(|st| st.invocation_id.as_str())
                .or(out.invocation_id.as_deref())
                .unwrap_or_default(),
        };
        self.apply_completion(entry, &out, completion, now);
    }

    /// Processes a single pending durable `RunRecord`, returning `true` if state changed.
    ///
    /// Flushes `checkpoint.json` BEFORE unlinking the record file for crash safety.
    fn process_pending_record(
        &self,
        inner: &mut ManagerInner,
        live_units: &HashMap<String, UnitState>,
        item: PendingRecord,
        now: DateTime<Utc>,
    ) -> Result<bool, String> {
        let PendingRecord { path, record } = item;
        let worker = record.worker.clone();

        let exists = inner.workers.contains_key(&worker) || inner.draining.contains_key(&worker);
        if !exists {
            warn!(worker = %worker, path = ?path, "discarding runlog record for unknown worker");
            self.ack_record(inner, &path)?;
            return Ok(false);
        }

        // ExecStopPost may lack INVOCATION_ID when the bus is down. The
        // durable filename is still stable for replay of that same record.
        let consumption_id = if record.invocation_id.is_empty() {
            format!("file:{}", path.display())
        } else {
            record.invocation_id.clone()
        };
        let already_consumed = {
            let entry = inner
                .workers
                .get(&worker)
                .or_else(|| inner.draining.get(&worker))
                .expect("checked existence");
            entry.consumed_invocations.contains(&consumption_id)
        };
        if already_consumed {
            debug!(
                worker = %worker,
                invocation_id = %record.invocation_id,
                "skipping already-consumed runlog record"
            );
            // The earlier in-memory update may have failed to reach disk.
            self.ack_record(inner, &path)?;
            return Ok(false);
        }

        // Determine whether this record resolves the current `OutstandingLaunch`, is a stale
        // mismatched record (while a newer launch is still Outstanding), or is an untracked
        // completion (e.g. finished while `sisyphus.service` was down).
        let match_decision = {
            let entry = inner
                .workers
                .get(&worker)
                .or_else(|| inner.draining.get(&worker))
                .expect("checked existence");
            match &entry.outstanding {
                Some(out) => {
                    let matches = match &out.invocation_id {
                        Some(out_inv) => {
                            !record.invocation_id.is_empty() && out_inv == &record.invocation_id
                        }
                        None => {
                            !live_units.contains_key(&worker)
                                && (record.finish_time
                                    + ChronoDuration::seconds(CLOCK_SKEW_TOLERANCE_SECS)
                                    >= out.requested_at)
                        }
                    };
                    if matches {
                        RecordMatch::Current
                    } else {
                        RecordMatch::StaleMismatch
                    }
                }
                None => RecordMatch::Untracked,
            }
        };

        match match_decision {
            RecordMatch::StaleMismatch => {
                // Critical race guard: NEVER clear `Outstanding` for a mismatched/stale invocation!
                warn!(
                    worker = %worker,
                    record_invocation = %record.invocation_id,
                    "ignoring stale runlog record that does not match current OutstandingLaunch"
                );
                let entry = entry_mut(inner, &worker).expect("checked existence");
                push_consumed_invocation(&mut entry.consumed_invocations, &consumption_id);
            }
            RecordMatch::Current => {
                let entry = entry_mut(inner, &worker).expect("checked existence");
                let out = entry.outstanding.take().expect("matched outstanding");
                entry.live = LiveRuntimeStats::default();
                let mut completion = AttemptCompletion::from_record(&record, &consumption_id);
                completion.start_time = record.start_time.or(Some(out.requested_at));
                self.apply_completion(entry, &out, completion, now);
                // A deployment or external restart can replace the unit before
                // the old completion is consumed. Keep its slot, not its old
                // timeout/stop intent, and checkpoint both changes together.
                if let Some(unit) = live_units.get(&worker)
                    && unit.is_live()
                    && !unit.invocation_id.is_empty()
                    && !entry.consumed_invocations.contains(&unit.invocation_id)
                {
                    entry.adopt(unit, now);
                }
            }
            RecordMatch::Untracked => {
                // Finished while sisyphus.service was down (or untracked external run).
                let implicit_out = OutstandingLaunch::new(
                    record.start_time.unwrap_or(record.finish_time),
                    false,
                    1,
                    None,
                );
                let entry = entry_mut(inner, &worker).expect("checked existence");
                self.apply_completion(
                    entry,
                    &implicit_out,
                    AttemptCompletion::from_record(&record, &consumption_id),
                    now,
                );
            }
        }
        self.ack_record(inner, &path)?;
        Ok(true)
    }

    fn ack_record(&self, inner: &mut ManagerInner, path: &std::path::Path) -> Result<(), String> {
        self.flush_checkpoint_locked(inner)?;
        // A failed unlink is cleanup debt, not a failed commit. Retain the
        // file for the deduplication path on the next pass; unrelated workers
        // must still get their deadlines and scheduling decisions this pass.
        if let Err(err) = remove_record(path) {
            warn!(%err, "cannot unlink checkpointed runlog; will retry");
        }
        Ok(())
    }

    fn apply_completion(
        &self,
        entry: &mut RepoEntry,
        out: &OutstandingLaunch,
        completion: AttemptCompletion<'_>,
        now: DateTime<Utc>,
    ) {
        let AttemptCompletion {
            outcome,
            exit_code,
            start_time,
            finish_time,
            duration_ns,
            invocation_id,
        } = completion;
        let outcome = out.outcome(outcome, finish_time);
        let worker_name = entry.name.clone();
        let attempt_duration_secs = duration_ns as f64 / 1e9;

        // Per-attempt metrics always update once per resolved attempt (never touching success_sync/fail_sync).
        self.metrics
            .record_attempt(&worker_name, outcome, attempt_duration_secs);

        entry.last_outcome = Some(outcome);
        entry.last_exit_code = exit_code;
        entry.last_start_time = start_time;
        entry.last_attempt_finished = Some(finish_time);
        entry.last_duration_ns = duration_ns;
        entry.live = LiveRuntimeStats::default();
        push_consumed_invocation(&mut entry.consumed_invocations, invocation_id);

        let cycle_duration_secs = entry
            .cycle_start_time
            .and_then(|s| (finish_time - s).num_milliseconds().try_into().ok())
            .map(|ms: u64| ms as f64 / 1000.0)
            .unwrap_or(attempt_duration_secs);

        match outcome {
            Outcome::Success => {
                entry.result = true;
                entry.last_finished = Some(finish_time);
                entry.consecutive_failures = 0;
                entry.current_attempt = 0;
                entry.next_retry_at = None;
                entry.cycle_start_time = None;
                self.metrics.record_final_outcome(
                    &worker_name,
                    Outcome::Success,
                    cycle_duration_secs,
                );
                info!(
                    worker = %worker_name,
                    attempt = out.attempt,
                    duration_secs = attempt_duration_secs,
                    "sync succeeded"
                );
            }
            Outcome::Canceled => {
                entry.current_attempt = 0;
                entry.next_retry_at = None;
                entry.cycle_start_time = None;
                self.metrics.record_final_outcome(
                    &worker_name,
                    Outcome::Canceled,
                    cycle_duration_secs,
                );
                info!(worker = %worker_name, "sync canceled");
            }
            Outcome::Fail | Outcome::Timeout | Outcome::Unknown => {
                let max_attempts = entry.retry_limit();
                if out.scheduled && out.attempt < max_attempts {
                    // Release concurrency slot during backoff and schedule next retry.
                    let backoff = entry.retry_interval();
                    entry.current_attempt = out.attempt;
                    entry.next_retry_at = Some(now + backoff.to_chrono_duration());
                    warn!(
                        worker = %worker_name,
                        attempt = out.attempt,
                        max_attempts,
                        retry_in = %backoff,
                        retry_in_secs = backoff.as_secs(),
                        outcome = outcome.as_str(),
                        "sync attempt failed; releasing slot for retry backoff"
                    );
                } else {
                    entry.result = false;
                    entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                    entry.current_attempt = 0;
                    entry.next_retry_at = None;
                    entry.cycle_start_time = None;
                    self.metrics
                        .record_final_outcome(&worker_name, outcome, cycle_duration_secs);
                    error!(
                        worker = %worker_name,
                        attempt = out.attempt,
                        consecutive_failures = entry.consecutive_failures,
                        outcome = outcome.as_str(),
                        exit_code = ?exit_code,
                        "sync cycle failed"
                    );
                }
            }
        }
    }

    async fn schedule_due_locked(
        &self,
        inner: &mut ManagerInner,
        now: DateTime<Utc>,
    ) -> Result<bool, String> {
        let mut dirty = false;
        // Explicit restarts follow trigger_worker semantics, including --force.
        // Do not block an unrelated queue entry on a still-stopping unit.
        let ready: Vec<_> = inner
            .pending_queue
            .iter()
            .filter_map(|q| match q.origin {
                LaunchOrigin::Restart { force }
                    if inner.workers.get(&q.worker)?.outstanding.is_none() =>
                {
                    Some((q.worker.clone(), force))
                }
                _ => None,
            })
            .collect();
        for (name, force) in ready {
            if force || active_count_locked(inner) < inner.concurrent_limit {
                self.launch_worker_locked(inner, &name, false, 1, now)
                    .await?;
                dirty = true;
            }
        }
        if !inner.running {
            return Ok(dirty);
        }
        let mut due_retries = Vec::new();
        let mut due_idle = Vec::new();

        for name in &inner.worker_order {
            let Some(entry) = inner.workers.get(name) else {
                continue;
            };
            if entry.outstanding.is_some() {
                continue;
            }
            if inner.pending_queue.iter().any(|q| &q.worker == name) {
                continue;
            }
            if let Some(retry_at) = entry.next_retry_at {
                if now >= retry_at {
                    due_retries.push(PendingLaunch {
                        worker: name.clone(),
                        origin: LaunchOrigin::Scheduled,
                        attempt: entry.current_attempt.saturating_add(1),
                    });
                }
            } else if entry.is_due(now) {
                due_idle.push(PendingLaunch {
                    worker: name.clone(),
                    origin: LaunchOrigin::Scheduled,
                    attempt: 1,
                });
            }
        }

        // Push due retries to front (preserving their relative order) and due idle to back.
        for name in due_retries.into_iter().rev() {
            inner.pending_queue.push_front(name);
            dirty = true;
        }
        for name in due_idle {
            inner.pending_queue.push_back(name);
            dirty = true;
        }

        // Sample once per admission pass. Jobs left in the queue do not hold
        // a worker slot or start their timeout while waiting for pressure to fall.
        if inner.pending_queue.is_empty() {
            return Ok(dirty);
        }
        let mut active = active_count_locked(inner);
        if active >= inner.concurrent_limit {
            return Ok(dirty);
        }
        let scheduled_cap = std::env::var_os("SISYPHUS_IO_PRESSURE")
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map_or(inner.concurrent_limit, |psi| {
                scheduled_limit(inner.concurrent_limit, &psi)
            });
        while active < inner.concurrent_limit {
            let Some(queued) = next_pending_launch(&inner.pending_queue, active, scheduled_cap)
            else {
                break;
            };
            let name = queued.worker.clone();
            self.launch_worker_locked(
                inner,
                &name,
                queued.origin == LaunchOrigin::Scheduled,
                queued.attempt,
                now,
            )
            .await?;
            dirty = true;
            active = active_count_locked(inner);
        }

        Ok(dirty)
    }

    async fn launch_worker_locked(
        &self,
        inner: &mut ManagerInner,
        name: &str,
        scheduled: bool,
        attempt: u32,
        now: DateTime<Utc>,
    ) -> Result<(), String> {
        // Reserve `OutstandingLaunch` BEFORE calling backend start so concurrent ticks or
        // crashes can never double-launch or leak slots.
        let previous = {
            let entry = inner
                .workers
                .get_mut(name)
                .ok_or_else(|| format!("worker {name:?} missing"))?;
            let previous = entry.clone();
            if attempt == 1 {
                entry.last_invoke_time = now;
                entry.cycle_start_time = Some(now);
            }
            entry.next_retry_at = None;
            entry.current_attempt = attempt;
            let timeout = entry.repo.as_ref().and_then(|r| r.sync.timeout);
            entry.outstanding = Some(OutstandingLaunch::new(now, scheduled, attempt, timeout));
            previous
        };
        if let Err(err) = self.flush_checkpoint_locked(inner) {
            // No launch happened. Undo the in-memory reservation too.
            inner.workers.insert(name.to_owned(), previous);
            return Err(err);
        }
        // Only dequeue after durable reservation, not on a failed write or
        // a later RPC error where systemd may already have started the job.
        inner.pending_queue.retain(|q| q.worker != name);

        match &inner.backend {
            BackendRuntime::Systemd {
                client,
                unit_template,
                runs_dir,
                ..
            } => {
                let unit = unit_name(unit_template, name).map_err(|e| e.to_string())?;
                let client = client.clone();
                let runs_dir = runs_dir.clone();

                info!(
                    worker = %name,
                    unit = %unit,
                    attempt,
                    scheduled,
                    "starting systemd sync unit"
                );
                match client.start_unit(&unit).await {
                    Ok(()) => {
                        if let Ok(Some(st)) = client.get_unit_state(&unit).await
                            && let Some(entry) = inner.workers.get_mut(name)
                        {
                            entry.observe_unit(&st);
                        }
                        Ok(())
                    }
                    Err(start_err) => {
                        warn!(
                            worker = %name,
                            unit = %unit,
                            error = %start_err,
                            "systemd start_unit returned error; inspecting live state & runlog to prevent leaked slots or double-counting"
                        );
                        // If the broker vanished after StartUnit we cannot know
                        // whether the launch succeeded. Keep its reservation until
                        // the replacement connection can reconcile the unit.
                        let probed = client
                            .get_unit_state(&unit)
                            .await
                            .map_err(|err| err.to_string())?;

                        // A timeout may mean only the reply was lost. Keep the
                        // durable reservation until a record or probe settles it.
                        if let Some(st) = &probed
                            && st.is_live()
                            && let Some(entry) = inner.workers.get_mut(name)
                        {
                            entry.observe_unit(st);
                            if entry.live.running || entry.live.stopping {
                                return Ok(());
                            }
                        }
                        if matches!(start_err, SystemdError::Timeout { .. })
                            || probed.as_ref().is_some_and(|st| st.job_pending)
                        {
                            return Ok(());
                        }

                        // Case 2: ExecStartPre failed and ExecStopPost ALREADY wrote a RunRecord ->
                        // consume that real RunRecord ONCE so we never double-count!
                        if let Ok(pending) = load_pending(&runs_dir) {
                            let probed_inv = probed
                                .as_ref()
                                .map(|s| s.invocation_id.as_str())
                                .filter(|s| !s.is_empty());
                            for item in pending {
                                if item.record.worker != name {
                                    continue;
                                }
                                let inv_matches = match probed_inv {
                                    Some(inv) => item.record.invocation_id == inv,
                                    None => {
                                        item.record.finish_time
                                            + ChronoDuration::seconds(CLOCK_SKEW_TOLERANCE_SECS)
                                            >= now
                                    }
                                };
                                if inv_matches {
                                    let empty_live = HashMap::new();
                                    self.process_pending_record(inner, &empty_live, item, now)?;
                                    return Ok(());
                                }
                            }
                        }

                        // Case 3: No live unit and no RunRecord -> clear Outstanding cleanly and
                        // apply failure/retry accounting once (recording probed InvocationID if any
                        // so a delayed ExecStopPost record cannot double-count later).
                        if let Some(entry) = inner.workers.get_mut(name)
                            && let Some(out) = entry.outstanding.take()
                        {
                            let inv = probed
                                .as_ref()
                                .map(|s| s.invocation_id.clone())
                                .unwrap_or_default();
                            let exit_code = probed.as_ref().map(|s| s.exec_main_status);
                            self.apply_completion(
                                entry,
                                &out,
                                AttemptCompletion::failed_start(now, exit_code, &inv),
                                Utc::now(),
                            );
                        }
                        Ok(())
                    }
                }
            }
            BackendRuntime::Local { runner, .. } => {
                match runner.spawn(previous.repo.expect("configured worker")) {
                    Ok((inv_id, started)) => {
                        if let Some(entry) = inner.workers.get_mut(name) {
                            if let Some(out) = entry.outstanding.as_mut() {
                                out.invocation_id = Some(inv_id);
                                out.observe_start(Some(started));
                            }
                            entry.live.running = true;
                            entry.live.start_time = Some(started);
                        }
                        Ok(())
                    }
                    Err(err) => {
                        warn!(worker = %name, error = %err, "failed to spawn local worker");
                        if let Some(entry) = inner.workers.get_mut(name)
                            && let Some(out) = entry.outstanding.take()
                        {
                            self.apply_completion(
                                entry,
                                &out,
                                AttemptCompletion::failed_start(now, Some(-1), ""),
                                Utc::now(),
                            );
                        }
                        Ok(())
                    }
                }
            }
        }
    }

    fn refresh_snapshots_locked(&self, inner: &ManagerInner) {
        let mut worker_metrics = Vec::with_capacity(inner.worker_order.len());
        let mut summary_workers = BTreeMap::new();
        let mut details = BTreeMap::new();

        let mut active_workers = 0usize;
        let mut retrying_workers = 0usize;

        for name in &inner.worker_order {
            let Some(entry) = inner.workers.get(name) else {
                continue;
            };
            let is_running = entry.outstanding.is_some();
            let is_queued = inner.pending_queue.iter().any(|q| &q.worker == name);
            let is_retrying = entry.next_retry_at.is_some();

            if is_running {
                active_workers += 1;
            }
            if is_retrying {
                retrying_workers += 1;
            }

            let detail = build_worker_detail(inner, name);

            if !entry.repo.as_ref().expect("configured worker").hidden {
                summary_workers.insert(
                    name.clone(),
                    WorkerStatusSimple {
                        result: entry.result,
                        last_finished: entry.last_finished.unwrap_or(entry.last_invoke_time),
                        idle: !is_running,
                        state: detail.state.clone(),
                        last_outcome: detail.last_outcome,
                        current_start_time: detail.current_start_time,
                        last_attempt_finished: detail.last_attempt_finished,
                        consecutive_failures: detail.consecutive_failures,
                        next_retry_at: detail.next_retry_at,
                        redirect_target: None,
                    },
                );
            }

            details.insert(name.clone(), detail);

            worker_metrics.push(WorkerMetricsSnapshot {
                name: name.clone(),
                running: is_running,
                queued: is_queued,
                retrying: is_retrying,
                last_result: entry.result,
                last_exit_code: entry.last_exit_code,
                last_start_time: entry.last_start_time,
                last_finish_time: entry.last_attempt_finished,
                // `entry.last_finished` is updated only on Outcome::Success, so keep
                // reporting it even after a subsequent failure for accurate staleness metrics.
                last_success_time: entry.last_finished,
                last_duration_secs: entry.last_duration_ns as f64 / 1e9,
                current_start_time: if is_running {
                    entry
                        .live
                        .start_time
                        .or_else(|| entry.outstanding.as_ref().map(|o| o.requested_at))
                } else {
                    None
                },
                interval_secs: entry.interval_secs_f64(),
                retry_attempt: if is_running || is_retrying {
                    entry.current_attempt
                } else {
                    0
                },
                consecutive_failures: entry.consecutive_failures,
                memory_bytes: entry.live.memory_current,
                memory_anon_bytes: entry.live.memory_anon,
                cpu_seconds: entry.live.cpu_usage_nsec as f64 / 1e9,
                io_read_bytes: entry.live.io_read_bytes,
                io_write_bytes: entry.live.io_write_bytes,
                tasks_current: entry.live.tasks_current,
            });
        }

        // Count active draining jobs in manager active count as well.
        active_workers += inner
            .draining
            .values()
            .filter(|e| e.outstanding.is_some())
            .count();

        let external_visible: Vec<(String, Option<String>)> = inner
            .external_repos
            .iter()
            .filter(|r| !r.hidden)
            .map(|r| {
                let redirect_target =
                    if matches!(r.serve.mode, ServeMode::Redir | ServeMode::RedirForce) {
                        r.serve.target.clone()
                    } else {
                        None
                    };
                (r.name.clone(), redirect_target)
            })
            .collect();

        let backend_kind = match inner.backend {
            BackendRuntime::Systemd { .. } => Backend::Systemd,
            BackendRuntime::Local { .. } => Backend::Local,
        };

        {
            let mut m = self
                .metrics_snapshot
                .write()
                .expect("metrics snapshot rwlock poisoned");
            *m = ManagerMetricsSnapshot {
                running: inner.running,
                concurrent_limit: inner.concurrent_limit,
                active_workers,
                queued_workers: inner.pending_queue.len(),
                retrying_workers,
                total_workers: inner.worker_order.len(),
                config_reload_timestamp: Some(inner.config_reload_timestamp),
                workers: worker_metrics,
            };
        }

        {
            let mut a = self
                .api_snapshot
                .write()
                .expect("api snapshot rwlock poisoned");
            *a = ApiReadSnapshot {
                running: inner.running,
                backend: backend_kind,
                interval: inner.interval.to_string(),
                interval_secs: inner.interval.as_secs(),
                concurrent_limit: inner.concurrent_limit,
                config_reload_timestamp: inner.config_reload_timestamp,
                pending_queue: inner
                    .pending_queue
                    .iter()
                    .map(|q| q.worker.clone())
                    .collect(),
                draining: inner
                    .draining
                    .values()
                    .filter(|e| e.outstanding.is_some())
                    .count(),
                summary_workers,
                external_visible,
                details,
            };
        }
    }
}

enum RecordMatch {
    Current,
    StaleMismatch,
    Untracked,
}

fn entry_mut<'a>(inner: &'a mut ManagerInner, name: &str) -> Option<&'a mut RepoEntry> {
    if inner.workers.contains_key(name) {
        inner.workers.get_mut(name)
    } else {
        inner.draining.get_mut(name)
    }
}

fn active_count_locked(inner: &ManagerInner) -> usize {
    inner
        .workers
        .values()
        .chain(inner.draining.values())
        .filter(|e| e.outstanding.is_some())
        .count()
}

fn poll_timer(period: Duration) -> tokio::time::Interval {
    let period = period.max(Duration::from_millis(1));
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer
}

impl Manager {
    fn flush_checkpoint_locked(&self, inner: &mut ManagerInner) -> Result<(), String> {
        let Some(path) = &inner.checkpoint_path else {
            return Ok(());
        };
        let mut ckpt = Checkpoint::default();
        for entry in inner.workers.values().chain(inner.draining.values()) {
            ckpt.worker_info
                .insert(entry.name.clone(), entry.to_checkpoint());
        }
        let result = save_checkpoint(path, &ckpt);
        inner.checkpoint_pending = result.is_err();
        result.map_err(|err| {
            self.metrics.checkpoint_failed();
            format!("failed to save checkpoint: {err}")
        })
    }
}

fn build_worker_detail(inner: &ManagerInner, name: &str) -> WorkerDetail {
    let entry = inner
        .workers
        .get(name)
        .or_else(|| inner.draining.get(name))
        .expect("worker must exist");
    let unit = match &inner.backend {
        BackendRuntime::Systemd { unit_template, .. } => unit_name(unit_template, name).ok(),
        BackendRuntime::Local { .. } => None,
    };
    let running = entry.outstanding.is_some() && !entry.live.stopping;
    let stopping = entry.live.stopping
        || entry
            .outstanding
            .as_ref()
            .is_some_and(|o| o.reason().is_some());
    let queued = inner.pending_queue.iter().any(|q| q.worker == name);
    let retrying = entry.next_retry_at.is_some();

    let state = if stopping {
        "stopping"
    } else if running {
        "running"
    } else if queued {
        "queued"
    } else if retrying {
        "retrying"
    } else {
        "idle"
    };

    WorkerDetail {
        name: entry.name.clone(),
        sync_type: SyncType::Command,
        unit_name: unit,
        state: state.to_owned(),
        running,
        stopping,
        queued,
        retrying,
        result: entry.result,
        last_outcome: entry.last_outcome,
        last_exit_code: entry.last_exit_code,
        last_invoke_time: entry.last_invoke_time,
        last_finished: entry.last_finished,
        last_start_time: entry.last_start_time,
        last_attempt_finished: entry.last_attempt_finished,
        last_duration_secs: entry.last_duration_ns as f64 / 1e9,
        current_start_time: if entry.outstanding.is_some() {
            entry
                .live
                .start_time
                .or_else(|| entry.outstanding.as_ref().map(|o| o.requested_at))
        } else {
            None
        },
        invocation_id: entry
            .outstanding
            .as_ref()
            .and_then(|o| o.invocation_id.clone()),
        interval: entry.sync_interval().to_string(),
        interval_secs: entry.interval_secs(),
        retry_limit: entry.retry_limit(),
        retry_interval: entry.retry_interval().to_string(),
        retry_interval_secs: entry.retry_interval_secs(),
        current_attempt: entry.current_attempt,
        consecutive_failures: entry.consecutive_failures,
        next_run_at: entry.next_run_at(),
        next_retry_at: entry.next_retry_at,
        memory_bytes: entry.live.memory_current,
        memory_anon_bytes: entry.live.memory_anon,
        memory_peak_bytes: entry.live.memory_peak,
        cpu_seconds: entry.live.cpu_usage_nsec as f64 / 1e9,
        io_read_bytes: entry.live.io_read_bytes,
        io_write_bytes: entry.live.io_write_bytes,
        tasks_current: entry.live.tasks_current,
        stdout: entry.stdout.clone(),
        stderr: entry.stderr.clone(),
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[test]
    fn pressure_only_caps_scheduled_work_for_valid_full_avg60() {
        let high = "some avg60=99.99\nfull avg10=0.01 avg60=40.00 avg300=1.00 total=1000";
        assert_eq!(scheduled_limit(6, high), 2);
        assert_eq!(scheduled_limit(1, high), 1);
        assert_eq!(scheduled_limit(6, "full avg60=20.0"), 4);
        assert_eq!(scheduled_limit(6, "full avg60=39.99"), 4);
        for sample in [
            "full avg60=19.99",
            "some avg60=60.00",
            "full avg10=80.0",
            "full avg60=?",
            "full avg60=inf",
            "full avg60=101.0",
            "",
        ] {
            assert_eq!(scheduled_limit(6, sample), 6, "{sample}");
        }
    }

    #[test]
    fn pressure_defers_retries_but_does_not_block_manual_work() {
        let launch = |origin, attempt| PendingLaunch {
            worker: String::new(),
            origin,
            attempt,
        };
        let mut queue = VecDeque::from([
            launch(LaunchOrigin::Restart { force: false }, 1),
            launch(LaunchOrigin::Scheduled, 2),
            launch(LaunchOrigin::Scheduled, 1),
            launch(LaunchOrigin::Manual, 1),
        ]);
        assert_eq!(
            next_pending_launch(&queue, 2, 2).unwrap().origin,
            LaunchOrigin::Manual
        );
        queue.pop_back();
        assert!(next_pending_launch(&queue, 3, 2).is_none());
        assert_eq!(next_pending_launch(&queue, 2, 4).unwrap().attempt, 2);
    }
}

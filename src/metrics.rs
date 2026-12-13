use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use prometheus::core::{Collector, Desc};
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, Opts, Registry, TextEncoder,
    proto,
};

use crate::systemd::Outcome;

const DURATION_BUCKETS: &[f64] = &[
    1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 1800.0, 3600.0, 7200.0, 14400.0,
];

/// Point-in-time snapshot of a single enabled non-external worker for Prometheus scraping.
#[derive(Debug, Clone, Default)]
pub struct WorkerMetricsSnapshot {
    pub name: String,
    pub running: bool,
    pub queued: bool,
    pub retrying: bool,
    pub last_result: bool,
    pub last_exit_code: Option<i32>,
    pub last_start_time: Option<DateTime<Utc>>,
    pub last_finish_time: Option<DateTime<Utc>>,
    pub last_success_time: Option<DateTime<Utc>>,
    pub last_duration_secs: f64,
    pub current_start_time: Option<DateTime<Utc>>,
    pub interval_secs: f64,
    pub retry_attempt: u32,
    pub consecutive_failures: u32,
    pub memory_bytes: u64,
    pub memory_anon_bytes: u64,
    pub cpu_seconds: f64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    pub tasks_current: u64,
}

/// Point-in-time snapshot of manager and worker state for live Prometheus gauge collection.
#[derive(Debug, Clone, Default)]
pub struct ManagerMetricsSnapshot {
    pub running: bool,
    pub concurrent_limit: usize,
    pub active_workers: usize,
    pub queued_workers: usize,
    pub retrying_workers: usize,
    pub total_workers: usize,
    pub config_reload_timestamp: Option<DateTime<Utc>>,
    pub workers: Vec<WorkerMetricsSnapshot>,
}

/// Prometheus registry and counters/histograms for `sisyphus`.
///
/// Uses `prometheus` crate (`default-features = false`) so legacy counters `success_sync`
/// and `fail_sync` emit with their exact historical metric names (no forced `_total` suffix).
#[derive(Clone)]
pub struct SisyphusMetrics {
    registry: Registry,
    success_sync: IntCounterVec,
    fail_sync: IntCounterVec,
    worker_attempts_total: IntCounterVec,
    sync_attempt_duration_seconds: HistogramVec,
    worker_sync_runs_total: IntCounterVec,
    sync_duration_seconds: HistogramVec,
    runlog_record_missing_total: IntCounterVec,
    checkpoint_write_failures: IntCounter,
}

impl SisyphusMetrics {
    pub fn new(snapshot: Arc<RwLock<ManagerMetricsSnapshot>>) -> Self {
        let registry = Registry::new();
        let checkpoint_write_failures = IntCounter::new(
            "sisyphus_checkpoint_write_failures_total",
            "Failed durable checkpoint writes.",
        )
        .expect("valid checkpoint counter");
        registry
            .register(Box::new(checkpoint_write_failures.clone()))
            .expect("register checkpoint counter");

        let success_sync = IntCounterVec::new(
            Opts::new(
                "success_sync",
                "How many successful synchronizations processed, partitioned by workers.",
            ),
            &["worker"],
        )
        .expect("valid success_sync opts");

        let fail_sync = IntCounterVec::new(
            Opts::new(
                "fail_sync",
                "How many failed synchronizations processed, partitioned by workers.",
            ),
            &["worker"],
        )
        .expect("valid fail_sync opts");

        let worker_attempts_total = IntCounterVec::new(
            Opts::new(
                "sisyphus_worker_attempts_total",
                "Total individual sync attempts executed per worker and outcome.",
            ),
            &["worker", "result"],
        )
        .expect("valid sisyphus_worker_attempts_total opts");

        let sync_attempt_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "sisyphus_sync_attempt_duration_seconds",
                "Duration in seconds of individual sync attempts by outcome.",
            )
            .buckets(DURATION_BUCKETS.to_vec()),
            &["result"],
        )
        .expect("valid sisyphus_sync_attempt_duration_seconds opts");

        let worker_sync_runs_total = IntCounterVec::new(
            Opts::new(
                "sisyphus_worker_sync_runs_total",
                "Total completed sync cycles (after retries) per worker and final outcome.",
            ),
            &["worker", "result"],
        )
        .expect("valid sisyphus_worker_sync_runs_total opts");

        let sync_duration_seconds = HistogramVec::new(
            HistogramOpts::new(
                "sisyphus_sync_duration_seconds",
                "Duration in seconds of completed sync cycles by final outcome.",
            )
            .buckets(DURATION_BUCKETS.to_vec()),
            &["result"],
        )
        .expect("valid sisyphus_sync_duration_seconds opts");

        let runlog_record_missing_total = IntCounterVec::new(
            Opts::new(
                "sisyphus_runlog_record_missing_total",
                "Total completions recovered without a durable runlog file.",
            ),
            &["worker"],
        )
        .expect("valid sisyphus_runlog_record_missing_total opts");

        registry
            .register(Box::new(success_sync.clone()))
            .expect("register success_sync");
        registry
            .register(Box::new(fail_sync.clone()))
            .expect("register fail_sync");
        registry
            .register(Box::new(worker_attempts_total.clone()))
            .expect("register sisyphus_worker_attempts_total");
        registry
            .register(Box::new(sync_attempt_duration_seconds.clone()))
            .expect("register sisyphus_sync_attempt_duration_seconds");
        registry
            .register(Box::new(worker_sync_runs_total.clone()))
            .expect("register sisyphus_worker_sync_runs_total");
        registry
            .register(Box::new(sync_duration_seconds.clone()))
            .expect("register sisyphus_sync_duration_seconds");
        registry
            .register(Box::new(runlog_record_missing_total.clone()))
            .expect("register sisyphus_runlog_record_missing_total");

        let collector = ManagerMetricsCollector::new(snapshot);
        registry
            .register(Box::new(collector))
            .expect("register ManagerMetricsCollector");

        Self {
            registry,
            success_sync,
            fail_sync,
            worker_attempts_total,
            sync_attempt_duration_seconds,
            worker_sync_runs_total,
            sync_duration_seconds,
            runlog_record_missing_total,
            checkpoint_write_failures,
        }
    }

    pub(crate) fn checkpoint_failed(&self) {
        self.checkpoint_write_failures.inc();
    }

    /// Forget worker series only once its last outstanding invocation has drained.
    pub(crate) fn remove_worker(&self, worker: &str) {
        for counter in [
            &self.success_sync,
            &self.fail_sync,
            &self.runlog_record_missing_total,
        ] {
            let _ = counter.remove_label_values(&[worker]);
        }
        for outcome in [
            Outcome::Success,
            Outcome::Fail,
            Outcome::Canceled,
            Outcome::Timeout,
            Outcome::Unknown,
        ] {
            let labels = [worker, outcome.as_str()];
            let _ = self.worker_attempts_total.remove_label_values(&labels);
            let _ = self.worker_sync_runs_total.remove_label_values(&labels);
        }
    }

    /// Pre-initializes `sisyphus_runlog_record_missing_total{worker}` to `0` for every enabled
    /// non-external worker so PromQL `increase(...[15m]) > 0` fires on the very first incident.
    pub fn init_workers<'a>(&self, workers: impl IntoIterator<Item = &'a str>) {
        for worker in workers {
            self.runlog_record_missing_total
                .with_label_values(&[worker])
                .inc_by(0);
        }
    }

    /// Records a single sync attempt (never updates legacy `success_sync` / `fail_sync`).
    pub fn record_attempt(&self, worker: &str, outcome: Outcome, duration_secs: f64) {
        let result = outcome.as_str();
        self.worker_attempts_total
            .with_label_values(&[worker, result])
            .inc();
        self.sync_attempt_duration_seconds
            .with_label_values(&[result])
            .observe(duration_secs.max(0.0));
    }

    /// Records the final outcome of a sync cycle (after retries complete or on manual/canceled finish).
    ///
    /// Updates `sisyphus_worker_sync_runs_total`, `sisyphus_sync_duration_seconds`, and legacy `success_sync`
    /// / `fail_sync` counters (`fail_sync` is never incremented on `"canceled"` or intermediate
    /// failed attempts that later succeed).
    pub fn record_final_outcome(&self, worker: &str, outcome: Outcome, duration_secs: f64) {
        let result = outcome.as_str();
        self.worker_sync_runs_total
            .with_label_values(&[worker, result])
            .inc();
        self.sync_duration_seconds
            .with_label_values(&[result])
            .observe(duration_secs.max(0.0));

        if outcome.is_success() {
            self.success_sync.with_label_values(&[worker]).inc();
            self.fail_sync.with_label_values(&[worker]).inc_by(0);
        } else if outcome.is_failure_for_legacy() {
            self.fail_sync.with_label_values(&[worker]).inc();
            self.success_sync.with_label_values(&[worker]).inc_by(0);
        }
    }

    /// Records a completion recovered without a durable runlog record.
    pub fn inc_record_missing(&self, worker: &str) {
        self.runlog_record_missing_total
            .with_label_values(&[worker])
            .inc();
    }

    /// Renders all metrics in Prometheus text exposition format 0.0.4.
    pub fn encode_text(&self) -> Result<String, prometheus::Error> {
        let metric_families = self.registry.gather();
        let encoder = TextEncoder::new();
        let mut buf = Vec::new();
        encoder.encode(&metric_families, &mut buf)?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    pub fn success_sync_count(&self, worker: &str) -> u64 {
        self.success_sync.with_label_values(&[worker]).get()
    }

    pub fn fail_sync_count(&self, worker: &str) -> u64 {
        self.fail_sync.with_label_values(&[worker]).get()
    }

    pub fn attempts_count(&self, worker: &str, outcome: Outcome) -> u64 {
        self.worker_attempts_total
            .with_label_values(&[worker, outcome.as_str()])
            .get()
    }

    pub fn sync_runs_count(&self, worker: &str, outcome: Outcome) -> u64 {
        self.worker_sync_runs_total
            .with_label_values(&[worker, outcome.as_str()])
            .get()
    }

    pub fn record_missing_count(&self, worker: &str) -> u64 {
        self.runlog_record_missing_total
            .with_label_values(&[worker])
            .get()
    }
}

struct ManagerMetricsCollector {
    snapshot: Arc<RwLock<ManagerMetricsSnapshot>>,
    descs: Vec<Desc>,
}

impl ManagerMetricsCollector {
    fn new(snapshot: Arc<RwLock<ManagerMetricsSnapshot>>) -> Self {
        let manager_specs = [
            (
                "sisyphus_manager_running",
                "Whether the Sisyphus scheduler is running (1) or paused (0).",
            ),
            (
                "sisyphus_manager_concurrent_limit",
                "Configured maximum concurrent sync workers.",
            ),
            (
                "sisyphus_manager_active_workers",
                "Number of currently active/outstanding sync workers.",
            ),
            (
                "sisyphus_manager_queued_workers",
                "Number of workers waiting in the pending queue.",
            ),
            (
                "sisyphus_manager_retrying_workers",
                "Number of workers waiting in retry backoff.",
            ),
            (
                "sisyphus_manager_total_workers",
                "Total enabled non-external workers configured.",
            ),
            (
                "sisyphus_manager_config_reload_timestamp_seconds",
                "Unix timestamp of last config load or reload.",
            ),
        ];

        let worker_specs = [
            (
                "sisyphus_worker_running",
                "Whether the worker is currently running (1) or not (0).",
            ),
            (
                "sisyphus_worker_queued",
                "Whether the worker is currently queued (1) or not (0).",
            ),
            (
                "sisyphus_worker_retrying",
                "Whether the worker is currently waiting to retry (1) or not (0).",
            ),
            (
                "sisyphus_worker_last_result",
                "Last sync cycle result (1 for success, 0 for failure).",
            ),
            (
                "sisyphus_worker_last_exit_code",
                "Exit status code of the last sync attempt (-1 if unknown).",
            ),
            (
                "sisyphus_worker_last_start_timestamp_seconds",
                "Unix timestamp when the last attempt started.",
            ),
            (
                "sisyphus_worker_last_finish_timestamp_seconds",
                "Unix timestamp when the last attempt finished.",
            ),
            (
                "sisyphus_worker_last_success_timestamp_seconds",
                "Unix timestamp of the last successful sync.",
            ),
            (
                "sisyphus_worker_last_duration_seconds",
                "Duration in seconds of the last completed attempt.",
            ),
            (
                "sisyphus_worker_current_duration_seconds",
                "Elapsed seconds of the currently running attempt (0 if idle).",
            ),
            (
                "sisyphus_worker_interval_seconds",
                "Configured fixed sync interval in seconds (0 for calendar schedules).",
            ),
            (
                "sisyphus_worker_retry_attempt",
                "Current retry attempt number (0 when idle/not retrying).",
            ),
            (
                "sisyphus_worker_consecutive_failures",
                "Number of consecutive failed sync cycles.",
            ),
            (
                "sisyphus_worker_memory_bytes",
                "Current total cgroup memory usage in bytes (including reclaimable page and VFS slab cache) for an active worker.",
            ),
            (
                "sisyphus_worker_memory_anon_bytes",
                "Current anonymous cgroup memory usage (process RSS/heap, excluding page and slab cache) in bytes for an active worker.",
            ),
            (
                "sisyphus_worker_cpu_seconds",
                "Cumulative cgroup CPU usage in seconds for an active worker.",
            ),
            (
                "sisyphus_worker_io_read_bytes",
                "Cumulative cgroup I/O read bytes for an active worker.",
            ),
            (
                "sisyphus_worker_io_write_bytes",
                "Cumulative cgroup I/O write bytes for an active worker.",
            ),
            (
                "sisyphus_worker_tasks_current",
                "Current cgroup task count for an active worker.",
            ),
        ];

        let mut descs = Vec::with_capacity(manager_specs.len() + worker_specs.len());
        for (name, help) in manager_specs {
            descs.push(
                Desc::new(name.to_owned(), help.to_owned(), vec![], Default::default())
                    .expect("valid manager metric desc"),
            );
        }
        for (name, help) in worker_specs {
            descs.push(
                Desc::new(
                    name.to_owned(),
                    help.to_owned(),
                    vec!["worker".to_owned()],
                    Default::default(),
                )
                .expect("valid worker metric desc"),
            );
        }

        Self { snapshot, descs }
    }
}

fn gauge_family_scalar(name: &str, help: &str, value: f64) -> proto::MetricFamily {
    let mut g = proto::Gauge::default();
    g.set_value(value);
    let mut m = proto::Metric::default();
    m.set_gauge(g);
    let mut mf = proto::MetricFamily::default();
    mf.set_name(name.to_owned());
    mf.set_help(help.to_owned());
    mf.set_field_type(proto::MetricType::GAUGE);
    mf.set_metric(vec![m]);
    mf
}

fn gauge_family_workers(
    name: &str,
    help: &str,
    workers: &[WorkerMetricsSnapshot],
    f: impl Fn(&WorkerMetricsSnapshot) -> f64,
) -> proto::MetricFamily {
    let mut metrics = Vec::with_capacity(workers.len());
    for w in workers {
        let mut lp = proto::LabelPair::default();
        lp.set_name("worker".to_owned());
        lp.set_value(w.name.clone());

        let mut g = proto::Gauge::default();
        g.set_value(f(w));

        let mut m = proto::Metric::default();
        m.set_label(vec![lp]);
        m.set_gauge(g);
        metrics.push(m);
    }

    let mut mf = proto::MetricFamily::default();
    mf.set_name(name.to_owned());
    mf.set_help(help.to_owned());
    mf.set_field_type(proto::MetricType::GAUGE);
    mf.set_metric(metrics);
    mf
}

fn ts_secs(dt: Option<DateTime<Utc>>) -> f64 {
    dt.map(|t| t.timestamp() as f64 + (t.timestamp_subsec_nanos() as f64 / 1e9))
        .unwrap_or(0.0)
}

impl Collector for ManagerMetricsCollector {
    fn desc(&self) -> Vec<&Desc> {
        self.descs.iter().collect()
    }

    fn collect(&self) -> Vec<proto::MetricFamily> {
        let snap = self
            .snapshot
            .read()
            .expect("metrics snapshot rwlock poisoned")
            .clone();
        let now = Utc::now();

        let mut families = vec![
            gauge_family_scalar(
                "sisyphus_manager_running",
                "Whether the Sisyphus scheduler is running (1) or paused (0).",
                if snap.running { 1.0 } else { 0.0 },
            ),
            gauge_family_scalar(
                "sisyphus_manager_concurrent_limit",
                "Configured maximum concurrent sync workers.",
                snap.concurrent_limit as f64,
            ),
            gauge_family_scalar(
                "sisyphus_manager_active_workers",
                "Number of currently active/outstanding sync workers.",
                snap.active_workers as f64,
            ),
            gauge_family_scalar(
                "sisyphus_manager_queued_workers",
                "Number of workers waiting in the pending queue.",
                snap.queued_workers as f64,
            ),
            gauge_family_scalar(
                "sisyphus_manager_retrying_workers",
                "Number of workers waiting in retry backoff.",
                snap.retrying_workers as f64,
            ),
            gauge_family_scalar(
                "sisyphus_manager_total_workers",
                "Total enabled non-external workers configured.",
                snap.total_workers as f64,
            ),
            gauge_family_scalar(
                "sisyphus_manager_config_reload_timestamp_seconds",
                "Unix timestamp of last config load or reload.",
                ts_secs(snap.config_reload_timestamp),
            ),
        ];

        if !snap.workers.is_empty() {
            let ws = &snap.workers;
            families.extend([
                gauge_family_workers(
                    "sisyphus_worker_running",
                    "Whether the worker is currently running (1) or not (0).",
                    ws,
                    |w| if w.running { 1.0 } else { 0.0 },
                ),
                gauge_family_workers(
                    "sisyphus_worker_queued",
                    "Whether the worker is currently queued (1) or not (0).",
                    ws,
                    |w| if w.queued { 1.0 } else { 0.0 },
                ),
                gauge_family_workers(
                    "sisyphus_worker_retrying",
                    "Whether the worker is currently waiting to retry (1) or not (0).",
                    ws,
                    |w| if w.retrying { 1.0 } else { 0.0 },
                ),
                gauge_family_workers(
                    "sisyphus_worker_last_result",
                    "Last sync cycle result (1 for success, 0 for failure).",
                    ws,
                    |w| if w.last_result { 1.0 } else { 0.0 },
                ),
                gauge_family_workers(
                    "sisyphus_worker_last_exit_code",
                    "Exit status code of the last sync attempt (-1 if unknown).",
                    ws,
                    |w| w.last_exit_code.map(f64::from).unwrap_or(-1.0),
                ),
                gauge_family_workers(
                    "sisyphus_worker_last_start_timestamp_seconds",
                    "Unix timestamp when the last attempt started.",
                    ws,
                    |w| ts_secs(w.last_start_time),
                ),
                gauge_family_workers(
                    "sisyphus_worker_last_finish_timestamp_seconds",
                    "Unix timestamp when the last attempt finished.",
                    ws,
                    |w| ts_secs(w.last_finish_time),
                ),
                gauge_family_workers(
                    "sisyphus_worker_last_success_timestamp_seconds",
                    "Unix timestamp of the last successful sync.",
                    ws,
                    |w| ts_secs(w.last_success_time),
                ),
                gauge_family_workers(
                    "sisyphus_worker_last_duration_seconds",
                    "Duration in seconds of the last completed attempt.",
                    ws,
                    |w| w.last_duration_secs,
                ),
                gauge_family_workers(
                    "sisyphus_worker_current_duration_seconds",
                    "Elapsed seconds of the currently running attempt (0 if idle).",
                    ws,
                    |w| {
                        if w.running {
                            w.current_start_time
                                .map(|s| (now - s).num_milliseconds().max(0) as f64 / 1000.0)
                                .unwrap_or(0.0)
                        } else {
                            0.0
                        }
                    },
                ),
                gauge_family_workers(
                    "sisyphus_worker_interval_seconds",
                    "Configured fixed sync interval in seconds (0 for calendar schedules).",
                    ws,
                    |w| w.interval_secs,
                ),
                gauge_family_workers(
                    "sisyphus_worker_retry_attempt",
                    "Current retry attempt number (0 when idle/not retrying).",
                    ws,
                    |w| w.retry_attempt as f64,
                ),
                gauge_family_workers(
                    "sisyphus_worker_consecutive_failures",
                    "Number of consecutive failed sync cycles.",
                    ws,
                    |w| w.consecutive_failures as f64,
                ),
                gauge_family_workers(
                    "sisyphus_worker_memory_bytes",
                    "Current total cgroup memory usage in bytes (including reclaimable page and VFS slab cache) for an active worker.",
                    ws,
                    |w| w.memory_bytes as f64,
                ),
                gauge_family_workers(
                    "sisyphus_worker_memory_anon_bytes",
                    "Current anonymous cgroup memory usage (process RSS/heap, excluding page and slab cache) in bytes for an active worker.",
                    ws,
                    |w| w.memory_anon_bytes as f64,
                ),
                gauge_family_workers(
                    "sisyphus_worker_cpu_seconds",
                    "Cumulative cgroup CPU usage in seconds for an active worker.",
                    ws,
                    |w| w.cpu_seconds,
                ),
                gauge_family_workers(
                    "sisyphus_worker_io_read_bytes",
                    "Cumulative cgroup I/O read bytes for an active worker.",
                    ws,
                    |w| w.io_read_bytes as f64,
                ),
                gauge_family_workers(
                    "sisyphus_worker_io_write_bytes",
                    "Cumulative cgroup I/O write bytes for an active worker.",
                    ws,
                    |w| w.io_write_bytes as f64,
                ),
                gauge_family_workers(
                    "sisyphus_worker_tasks_current",
                    "Current cgroup task count for an active worker.",
                    ws,
                    |w| w.tasks_current as f64,
                ),
            ]);
        }

        families
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_exact_legacy_names_and_separates_attempts_from_final_outcomes() {
        let snap = Arc::new(RwLock::new(ManagerMetricsSnapshot {
            running: true,
            concurrent_limit: 5,
            active_workers: 1,
            queued_workers: 0,
            retrying_workers: 0,
            total_workers: 1,
            config_reload_timestamp: Some(Utc::now()),
            workers: vec![WorkerMetricsSnapshot {
                name: "kali".to_owned(),
                running: true,
                last_result: true,
                last_exit_code: Some(0),
                interval_secs: 3600.0,
                memory_bytes: 1024,
                memory_anon_bytes: 256,
                tasks_current: 2,
                ..Default::default()
            }],
        }));

        let metrics = SisyphusMetrics::new(snap);
        metrics.init_workers(["kali"]);

        // Pre-initialized missing-record counter must appear at 0 immediately.
        let initial_text = metrics.encode_text().unwrap();
        assert!(initial_text.contains("sisyphus_runlog_record_missing_total{worker=\"kali\"} 0"));

        // Attempt 1 fails -> only attempt counter increments, legacy fail_sync stays 0.
        metrics.record_attempt("kali", Outcome::Fail, 12.5);
        assert_eq!(metrics.attempts_count("kali", Outcome::Fail), 1);
        assert_eq!(metrics.fail_sync_count("kali"), 0);
        assert_eq!(metrics.success_sync_count("kali"), 0);

        // Attempt 2 succeeds -> final outcome succeeds, legacy fail_sync remains 0!
        metrics.record_attempt("kali", Outcome::Success, 30.0);
        metrics.record_final_outcome("kali", Outcome::Success, 42.5);
        assert_eq!(metrics.success_sync_count("kali"), 1);
        assert_eq!(metrics.fail_sync_count("kali"), 0);
        assert_eq!(metrics.sync_runs_count("kali", Outcome::Success), 1);
        assert_eq!(metrics.sync_runs_count("kali", Outcome::Fail), 0);

        // Canceled final outcome does not increment fail_sync.
        metrics.record_final_outcome("kali", Outcome::Canceled, 5.0);
        assert_eq!(metrics.fail_sync_count("kali"), 0);

        metrics.inc_record_missing("kali");
        assert_eq!(metrics.record_missing_count("kali"), 1);

        let text = metrics.encode_text().unwrap();
        assert!(text.contains("success_sync{worker=\"kali\"} 1"));
        assert!(text.contains("fail_sync{worker=\"kali\"} 0"));
        assert!(!text.contains("success_sync_total"));
        assert!(!text.contains("fail_sync_total"));
        assert!(text.contains("sisyphus_worker_attempts_total{result=\"fail\",worker=\"kali\"} 1"));
        assert!(
            text.contains("sisyphus_worker_sync_runs_total{result=\"success\",worker=\"kali\"} 1")
        );
        assert!(text.contains("sisyphus_runlog_record_missing_total{worker=\"kali\"} 1"));
        assert!(text.contains("sisyphus_manager_running 1"));
        assert!(text.contains("sisyphus_worker_memory_bytes{worker=\"kali\"} 1024"));
        assert!(text.contains("sisyphus_worker_memory_anon_bytes{worker=\"kali\"} 256"));
    }
}

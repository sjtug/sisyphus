use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::{Duration as ChronoDuration, Utc};
use sisyphus::checkpoint::{OutstandingLaunch, StopReason, load_checkpoint, save_checkpoint};
use sisyphus::config::{Backend, CliOverrides, Config, LogLevel, TimeSpan};
use sisyphus::http_api::{ApiState, admin_router, exporter_router, public_router};
use sisyphus::listen::{listen_tcp, listen_unix};
use sisyphus::manager::{Manager, ManagerStatusSummary};
use sisyphus::runlog::{RunRecord, load_pending, write_record};
use sisyphus::systemd::fake::FakeSystemdClient;
use sisyphus::systemd::{Outcome, SystemdError, UnitState};
use tempfile::TempDir;
use tokio::sync::watch;
use tower::ServiceExt;

fn sisyphus_bin() -> &'static str {
    env!("CARGO_BIN_EXE_sisyphus")
}

#[allow(clippy::too_many_arguments)]
fn make_record(
    inv: &str,
    unit: &str,
    instance: &str,
    worker: &str,
    service_result: &str,
    exit_code: &str,
    exit_status: i32,
    outcome: Outcome,
) -> RunRecord {
    let now = Utc::now();
    RunRecord {
        invocation_id: inv.to_owned(),
        unit_name: unit.to_owned(),
        instance: instance.to_owned(),
        worker: worker.to_owned(),
        service_result: service_result.to_owned(),
        exit_code: exit_code.to_owned(),
        exit_status,
        outcome,
        start_time: Some(now - ChronoDuration::seconds(2)),
        finish_time: now,
        duration_ns: 2_000_000_000,
        cpu_usage_nsec: 100_000_000,
        io_read_bytes: 1024,
        io_write_bytes: 2048,
        memory_peak_bytes: 8 * 1024 * 1024,
    }
}

fn systemd_config(tmp: &Path, body: &str) -> (Config, std::path::PathBuf, std::path::PathBuf) {
    let ckpt = tmp.join("checkpoint.json");
    let runs = tmp.join("runs");
    let full = format!(
        r#"
scheduler poll-interval="1s" concurrent-limit=2 checkpoint="{ckpt}"
executor systemd unit-template="sisyphus-sync@.service" slice="sisyphus-sync.slice" runs-dir="{runs}" record-missing-grace="1s"

{body}
"#,
        ckpt = ckpt.display(),
        runs = runs.display(),
    );
    let cfg_path = tmp.join("config.kdl");
    fs::write(&cfg_path, &full).unwrap();
    let cfg = Config::load_file(&cfg_path, &CliOverrides::default()).unwrap();
    (cfg, cfg_path, runs)
}

#[tokio::test]
async fn scheduled_launch_durable_runlog_and_deployment_survival() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "a/_b" { sync script="/bin/true" interval="1h" max-attempts=2 retry-interval="1s" }
"#,
    );

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr1 = Manager::new_systemd(
        cfg.clone(),
        vec![cfg_path.clone()],
        CliOverrides::default(),
        fake.clone(),
    )
    .unwrap();

    // Pre-initialized missing-record counter starts at 0.
    assert!(
        mgr1.metrics()
            .encode_text()
            .unwrap()
            .contains("sisyphus_runlog_record_missing_total{worker=\"a/_b\"} 0")
    );

    // Tick 1 launches a/_b -> sisyphus-sync@a_s__b.service.
    mgr1.reconcile_once().await.unwrap();
    assert_eq!(fake.started_units(), vec!["sisyphus-sync@a_s__b.service"]);
    let inv_id = fake
        .unit_invocation_id("sisyphus-sync@a_s__b.service")
        .expect("unit should be active");
    assert!(!mgr1.summary().worker_status["a/_b"].idle);

    // Simulate sisyphus.service restart mid-run: shutdown() must NOT stop active unit!
    mgr1.shutdown().await;
    assert!(fake.stopped_units().is_empty());

    // Manager #2 starts from persisted checkpoint.json and adopts the running unit without double launch.
    let mgr2 =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();
    mgr2.reconcile_once().await.unwrap();
    assert_eq!(
        fake.started_units().len(),
        1,
        "must not double-launch active unit"
    );
    assert!(!mgr2.summary().worker_status["a/_b"].idle);
    assert_eq!(mgr2.detail().active_workers, 1);

    // Unit exits 0 and ExecStopPost writes durable record.
    fake.finish_unit(
        "sisyphus-sync@a_s__b.service",
        "success",
        "exited",
        0,
        false,
    );
    let rec = make_record(
        &inv_id,
        "sisyphus-sync@a_s__b.service",
        "a_s__b",
        "a/_b",
        "success",
        "exited",
        0,
        Outcome::Success,
    );
    write_record(&runs, &rec).unwrap();

    mgr2.reconcile_once().await.unwrap();
    assert!(
        load_pending(&runs).unwrap().is_empty(),
        "record must be unlinked"
    );
    assert!(mgr2.summary().worker_status["a/_b"].idle);
    assert!(mgr2.summary().worker_status["a/_b"].result);
    assert_eq!(mgr2.metrics().success_sync_count("a/_b"), 1);
    assert_eq!(mgr2.metrics().fail_sync_count("a/_b"), 0);
}

#[tokio::test]
async fn finished_while_down_record_consumed_after_unit_unloaded() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "quick-ok" { sync script="/bin/true" interval="1h" }
"#,
    );

    // Pre-seed checkpoint so quick-ok is NOT immediately due on startup.
    let old_time = Utc::now() - ChronoDuration::seconds(60);
    fs::write(
        tmp.path().join("checkpoint.json"),
        serde_json::json!({
            "worker_info": {
                "quick-ok": {
                    "last_invoke_time": old_time,
                    "last_finished": old_time,
                    "result": false
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    // Job ran and exited while sisyphus.service was down; systemd unloaded the unit, leaving only runlog.
    let rec = make_record(
        "inv-while-down",
        "sisyphus-sync@quick-ok.service",
        "quick-ok",
        "quick-ok",
        "success",
        "exited",
        0,
        Outcome::Success,
    );
    let expected_finish = rec.finish_time;
    write_record(&runs, &rec).unwrap();

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();
    mgr.reconcile_once().await.unwrap();

    assert!(load_pending(&runs).unwrap().is_empty());
    assert!(fake.started_units().is_empty());
    assert_eq!(mgr.metrics().success_sync_count("quick-ok"), 1);
    let st = &mgr.summary().worker_status["quick-ok"];
    assert!(st.result);
    assert!(st.idle);
    assert_eq!(st.last_finished, expected_finish);
}

#[tokio::test]
async fn interleaving_race_and_stale_mismatched_record_do_not_clear_outstanding() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "slow" { sync script="/bin/true" interval="1s" }
"#,
    );

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();

    // Tick 1 launches `slow`.
    mgr.reconcile_once().await.unwrap();
    let current_inv = fake
        .unit_invocation_id("sisyphus-sync@slow.service")
        .unwrap();
    assert_eq!(fake.started_units().len(), 1);

    // Drop a stale record for a DIFFERENT invocation ID while `current_inv` is still active.
    let stale = make_record(
        "inv-stale-old",
        "sisyphus-sync@slow.service",
        "slow",
        "slow",
        "exit-code",
        "exited",
        1,
        Outcome::Fail,
    );
    write_record(&runs, &stale).unwrap();

    mgr.reconcile_once().await.unwrap();
    // Stale record must be cleaned up WITHOUT clearing Outstanding or incrementing fail_sync!
    assert!(load_pending(&runs).unwrap().is_empty());
    assert!(!mgr.summary().worker_status["slow"].idle);
    assert_eq!(mgr.metrics().fail_sync_count("slow"), 0);
    assert_eq!(fake.started_units().len(), 1);

    // Now simulate the interleaving race: unit finishes & writes its record right at list_units.
    let runs_clone = runs.clone();
    let inv_clone = current_inv.clone();
    fake.push_list_hook(move |st| {
        st.units.remove("sisyphus-sync@slow.service");
        let rec = make_record(
            &inv_clone,
            "sisyphus-sync@slow.service",
            "slow",
            "slow",
            "success",
            "exited",
            0,
            Outcome::Success,
        );
        write_record(&runs_clone, &rec).unwrap();
    });

    mgr.reconcile_once().await.unwrap();
    assert_eq!(mgr.metrics().success_sync_count("slow"), 1);
    assert!(mgr.summary().worker_status["slow"].idle);
    assert_eq!(
        fake.started_units().len(),
        1,
        "must not double-launch on same tick"
    );
}

#[tokio::test]
async fn failed_start_unit_releases_slot_and_deduplicates_exec_start_pre_record() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "alpha" { sync script="/bin/true" interval="1h" max-attempts=2 retry-interval="1min" }
repo "beta" { sync script="/bin/true" interval="1h" max-attempts=2 retry-interval="1min" }
"#,
    );

    let fake = Arc::new(FakeSystemdClient::new());

    // 1. Alpha hits a transport/unit-not-found error (no unit created, no record).
    fake.push_start_hook(|unit, _| {
        assert_eq!(unit, "sisyphus-sync@alpha.service");
        Err(SystemdError::Dbus("unit file not found".to_owned()))
    });

    // 2. Beta fails in ExecStartPre: systemd marks unit failed + ExecStopPost writes RunRecord
    //    AND StartUnit returns JobFailed! Must count EXACTLY ONCE (no double-counting).
    let runs_for_hook = runs.clone();
    fake.push_start_hook(move |unit, st| {
        assert_eq!(unit, "sisyphus-sync@beta.service");
        let inv = st.alloc_invocation_id();
        let now = Utc::now();
        st.units.insert(
            unit.to_owned(),
            UnitState {
                name: unit.to_owned(),
                load_state: "loaded".to_owned(),
                active_state: "failed".to_owned(),
                sub_state: "failed".to_owned(),
                result: "exit-code".to_owned(),
                exec_main_code: "exited".to_owned(),
                exec_main_status: 125,
                invocation_id: inv.clone(),
                start_time: Some(now),
                exit_time: Some(now),
                ..Default::default()
            },
        );
        let rec = make_record(
            &inv,
            unit,
            "beta",
            "beta",
            "exit-code",
            "exited",
            125,
            Outcome::Fail,
        );
        write_record(&runs_for_hook, &rec).unwrap();
        Err(SystemdError::JobFailed {
            unit: unit.to_owned(),
            result: "failed".to_owned(),
        })
    });

    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();
    mgr.reconcile_once().await.unwrap();

    // Neither worker leaked an active slot; both entered retry backoff cleanly.
    assert_eq!(mgr.detail().active_workers, 0);
    assert_eq!(mgr.detail().retrying_workers, 2);
    assert_eq!(mgr.metrics().attempts_count("alpha", Outcome::Fail), 1);
    assert_eq!(mgr.metrics().attempts_count("beta", Outcome::Fail), 1);
    assert_eq!(mgr.get_worker("beta").unwrap().last_exit_code, Some(125));
    assert!(load_pending(&runs).unwrap().is_empty());

    // A second reconcile must NOT re-count beta's failed unit state!
    mgr.reconcile_once().await.unwrap();
    assert_eq!(mgr.metrics().attempts_count("beta", Outcome::Fail), 1);
    assert_eq!(mgr.metrics().fail_sync_count("beta"), 0);
}

#[tokio::test]
async fn missing_record_recovery_terminal_fallback_and_unloaded_grace() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, _runs) = systemd_config(
        tmp.path(),
        r#"
repo "loaded-fail" { sync script="/bin/true" interval="1h" max-attempts=1 }
repo "unloaded-lost" { sync script="/bin/true" interval="1h" max-attempts=1 }
"#,
    );

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();
    mgr.reconcile_once().await.unwrap();
    assert_eq!(mgr.detail().active_workers, 2);

    // (a) `loaded-fail` exits 42 and stays loaded, with NO runlog written.
    fake.finish_unit(
        "sisyphus-sync@loaded-fail.service",
        "exit-code",
        "exited",
        42,
        true,
    );
    // (b) `unloaded-lost` exits and unloads completely, with NO runlog written.
    fake.finish_unit(
        "sisyphus-sync@unloaded-lost.service",
        "success",
        "exited",
        0,
        false,
    );

    // First reconcile: `loaded-fail` recovers immediately from D-Bus; `unloaded-lost` starts grace timer.
    mgr.reconcile_once().await.unwrap();
    assert_eq!(mgr.metrics().record_missing_count("loaded-fail"), 1);
    assert_eq!(mgr.metrics().fail_sync_count("loaded-fail"), 1);
    assert_eq!(
        mgr.get_worker("loaded-fail").unwrap().last_exit_code,
        Some(42)
    );
    assert_eq!(
        mgr.detail().active_workers,
        1,
        "unloaded-lost must wait for grace"
    );
    assert_eq!(mgr.metrics().record_missing_count("unloaded-lost"), 0);

    // Wait past `record_missing_grace = 1`s -> `unloaded-lost` recovers with Unknown outcome.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    mgr.reconcile_once().await.unwrap();
    assert_eq!(mgr.detail().active_workers, 0);
    assert_eq!(mgr.metrics().record_missing_count("unloaded-lost"), 1);
    assert_eq!(mgr.metrics().fail_sync_count("unloaded-lost"), 1);
    assert_eq!(
        mgr.get_worker("unloaded-lost").unwrap().last_outcome,
        Some(Outcome::Unknown)
    );
}

#[tokio::test]
async fn fail_then_succeed_retry_keeps_legacy_fail_sync_zero() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "flaky" { sync script="/bin/true" interval="1h" max-attempts=3 retry-interval="1s" }
"#,
    );

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();

    // Attempt 1 launches and fails.
    mgr.reconcile_once().await.unwrap();
    let inv1 = fake
        .unit_invocation_id("sisyphus-sync@flaky.service")
        .unwrap();
    fake.finish_unit(
        "sisyphus-sync@flaky.service",
        "exit-code",
        "exited",
        1,
        false,
    );
    write_record(
        &runs,
        &make_record(
            &inv1,
            "sisyphus-sync@flaky.service",
            "flaky",
            "flaky",
            "exit-code",
            "exited",
            1,
            Outcome::Fail,
        ),
    )
    .unwrap();

    mgr.reconcile_once().await.unwrap();
    assert_eq!(
        mgr.detail().active_workers,
        0,
        "slot released during retry backoff"
    );
    assert_eq!(mgr.detail().retrying_workers, 1);
    assert_eq!(mgr.metrics().attempts_count("flaky", Outcome::Fail), 1);
    assert_eq!(mgr.metrics().fail_sync_count("flaky"), 0);
    assert_eq!(mgr.metrics().success_sync_count("flaky"), 0);

    // Wait for 1s retry backoff -> attempt 2 launches and succeeds.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    mgr.reconcile_once().await.unwrap();
    let inv2 = fake
        .unit_invocation_id("sisyphus-sync@flaky.service")
        .unwrap();
    assert_ne!(inv1, inv2);

    fake.finish_unit("sisyphus-sync@flaky.service", "success", "exited", 0, false);
    write_record(
        &runs,
        &make_record(
            &inv2,
            "sisyphus-sync@flaky.service",
            "flaky",
            "flaky",
            "success",
            "exited",
            0,
            Outcome::Success,
        ),
    )
    .unwrap();

    mgr.reconcile_once().await.unwrap();
    assert_eq!(mgr.metrics().attempts_count("flaky", Outcome::Fail), 1);
    assert_eq!(mgr.metrics().attempts_count("flaky", Outcome::Success), 1);
    assert_eq!(mgr.metrics().success_sync_count("flaky"), 1);
    assert_eq!(
        mgr.metrics().fail_sync_count("flaky"),
        0,
        "fail_sync must stay 0 when retry succeeds"
    );
    assert_eq!(mgr.metrics().sync_runs_count("flaky", Outcome::Fail), 0);
    assert_eq!(mgr.metrics().sync_runs_count("flaky", Outcome::Success), 1);
}

#[tokio::test]
async fn manual_external_start_no_retry_and_manual_stop_canceled() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "manual-fail" { sync script="/bin/true" interval="1h" max-attempts=3 retry-interval="1s" }
repo "manual-stop" { sync script="/bin/true" interval="1h" max-attempts=3 retry-interval="1s" }
"#,
    );

    // Seed fresh checkpoint so scheduler doesn't auto-launch them.
    let recent = Utc::now();
    fs::write(
        tmp.path().join("checkpoint.json"),
        serde_json::json!({
            "worker_info": {
                "manual-fail": { "last_invoke_time": recent, "last_finished": recent, "result": true },
                "manual-stop": { "last_invoke_time": recent, "last_finished": recent, "result": true }
            }
        })
        .to_string(),
    )
    .unwrap();

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();

    // Operator runs `systemctl start sisyphus-sync@manual-fail.service` externally.
    let ext_inv = fake.insert_running_unit("sisyphus-sync@manual-fail.service", None);
    mgr.reconcile_once().await.unwrap();
    assert!(!mgr.summary().worker_status["manual-fail"].idle);

    // External manual run fails -> must NOT auto-retry.
    fake.finish_unit(
        "sisyphus-sync@manual-fail.service",
        "exit-code",
        "exited",
        2,
        false,
    );
    write_record(
        &runs,
        &make_record(
            &ext_inv,
            "sisyphus-sync@manual-fail.service",
            "manual-fail",
            "manual-fail",
            "exit-code",
            "exited",
            2,
            Outcome::Fail,
        ),
    )
    .unwrap();
    mgr.reconcile_once().await.unwrap();
    assert_eq!(mgr.detail().retrying_workers, 0);
    assert_eq!(mgr.metrics().fail_sync_count("manual-fail"), 1);

    // Trigger manual-stop and stop via manager.stop_worker -> canceled, fail_sync == 0, no retry.
    mgr.trigger_worker("manual-stop", false).await.unwrap();
    let stop_inv = fake
        .unit_invocation_id("sisyphus-sync@manual-stop.service")
        .unwrap();
    write_record(
        &runs,
        &make_record(
            &stop_inv,
            "sisyphus-sync@manual-stop.service",
            "manual-stop",
            "manual-stop",
            "success",
            "killed",
            15,
            Outcome::Canceled,
        ),
    )
    .unwrap();
    mgr.stop_worker("manual-stop").await.unwrap();
    assert_eq!(
        mgr.metrics()
            .sync_runs_count("manual-stop", Outcome::Canceled),
        1
    );
    assert_eq!(mgr.metrics().fail_sync_count("manual-stop"), 0);
    assert_eq!(
        mgr.get_worker("manual-stop").unwrap().consecutive_failures,
        0
    );
    assert_eq!(mgr.detail().retrying_workers, 0);
}

#[tokio::test]
async fn reload_from_file_preserves_cli_overrides_and_drains_removed_active_repo() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.kdl");
    let host_ckpt = tmp.path().join("host-checkpoint.json");
    let host_runs = tmp.path().join("host-runs");

    // On-disk config has defaults overridden at startup by CliOverrides.
    let initial_kdl = r#"
scheduler poll-interval="10s" concurrent-limit=2 checkpoint="/data/checkpoint.json"
metrics listen=":8081"
repo "alpha" { sync script="/bin/true" interval="1h" }
repo "beta" { sync script="/bin/true" interval="1h" }
"#;
    fs::write(&cfg_path, initial_kdl).unwrap();

    let overrides = CliOverrides {
        checkpoint: Some(host_ckpt.clone()),
        backend: Some(Backend::Systemd),
        systemd_template: Some("sisyphus-sync@.service".to_owned()),
        systemd_slice: Some("sisyphus-sync.slice".to_owned()),
        runs_dir: Some(host_runs.clone()),
        metrics_listen: Some(vec!["127.0.0.1:8081".to_owned()]),
        ..Default::default()
    };

    let cfg = Config::load_file(&cfg_path, &overrides).unwrap();
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = Manager::new_systemd(cfg, vec![cfg_path.clone()], overrides, fake.clone()).unwrap();

    // Launch alpha & beta.
    mgr.reconcile_once().await.unwrap();
    let alpha_inv = fake
        .unit_invocation_id("sisyphus-sync@alpha.service")
        .unwrap();
    assert!(host_ckpt.exists());

    // Update on-disk config: remove alpha, add gamma, bump concurrent_limit=4, change metrics.listen.
    let updated_kdl = r#"
scheduler poll-interval="15s" concurrent-limit=4 checkpoint="/data/checkpoint.json"
metrics listen=":9999"
repo "beta" { sync script="/bin/true" interval="1h" }
repo "gamma" { sync script="/bin/true" interval="1h" }
"#;
    fs::write(&cfg_path, updated_kdl).unwrap();

    let reload = mgr.reload_from_file().await.unwrap();
    assert_eq!(reload.added, 1);
    assert_eq!(reload.updated, 1);
    assert_eq!(reload.draining, 1, "active removed worker alpha must drain");
    assert_eq!(mgr.detail().concurrent_limit, 4);
    assert!(
        mgr.metrics()
            .encode_text()
            .unwrap()
            .contains(r#"worker="alpha""#)
    );
    assert!(
        fake.stopped_units().is_empty(),
        "reload must not interrupt active alpha"
    );
    assert!(
        mgr.metrics()
            .encode_text()
            .unwrap()
            .contains("sisyphus_runlog_record_missing_total{worker=\"gamma\"} 0")
    );

    // Finish draining alpha -> pruned cleanly and host_ckpt still updated (not /data/checkpoint.json).
    fake.finish_unit("sisyphus-sync@alpha.service", "success", "exited", 0, false);
    write_record(
        &host_runs,
        &make_record(
            &alpha_inv,
            "sisyphus-sync@alpha.service",
            "alpha",
            "alpha",
            "success",
            "exited",
            0,
            Outcome::Success,
        ),
    )
    .unwrap();
    mgr.reconcile_once().await.unwrap();
    assert!(load_pending(&host_runs).unwrap().is_empty());
    assert!(
        !mgr.metrics()
            .encode_text()
            .unwrap()
            .contains(r#"worker="alpha""#)
    );
}

#[tokio::test]
async fn listener_isolation_summary_visibility_and_unix_ctl() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, _runs) = systemd_config(
        tmp.path(),
        r#"
repo "visible-shell" { sync script="/bin/true" interval="1h" }
repo "hidden-shell" hidden=#true { sync script="/bin/true" interval="1h" }
repo "disabled-shell" { sync enabled=#false script="/bin/true" interval="1h" }
repo "external-visible" { sync external }
repo "external-hidden" hidden=#true { sync external }
/- repo "external-disabled" { sync external }
"#,
    );

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake).unwrap();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let state = ApiState {
        manager: mgr.clone(),
        shutdown_tx: shutdown_tx.clone(),
    };

    // 1. Verify public_router allows ONLY GET /sisyphus/v1/manager/summary (and legacy
    //    GET /lug/v1/manager/summary) and rejects all admin endpoints under both prefixes.
    let pub_app = public_router(state.clone());
    for summary_path in ["/sisyphus/v1/manager/summary", "/lug/v1/manager/summary"] {
        let resp = pub_app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(summary_path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "path {summary_path}");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let summary: ManagerStatusSummary = serde_json::from_slice(&body).unwrap();
        assert!(summary.running);
        assert!(summary.worker_status.contains_key("visible-shell"));
        assert!(summary.worker_status.contains_key("external-visible"));
        assert!(summary.worker_status["external-visible"].idle);
        assert!(summary.worker_status["external-visible"].result);
        assert!(!summary.worker_status.contains_key("hidden-shell"));
        assert!(!summary.worker_status.contains_key("disabled-shell"));
        assert!(!summary.worker_status.contains_key("external-hidden"));
        assert!(!summary.worker_status.contains_key("external-disabled"));
    }

    for (method, path) in [
        (Method::GET, "/sisyphus/v1/admin/manager/detail"),
        (Method::POST, "/sisyphus/v1/admin/manager/stop"),
        (
            Method::POST,
            "/sisyphus/v1/admin/worker/start?name=visible-shell",
        ),
        (Method::DELETE, "/sisyphus/v1/admin/manager"),
        (Method::GET, "/lug/v1/admin/manager/detail"),
        (Method::POST, "/lug/v1/admin/manager/stop"),
        (
            Method::POST,
            "/lug/v1/admin/worker/start?name=visible-shell",
        ),
        (Method::DELETE, "/lug/v1/admin/manager"),
    ] {
        let resp = pub_app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for {path}"
        );
    }
    assert!(
        mgr.summary().running,
        "403 rejections must not mutate manager"
    );

    // 2. Verify exporter_router returns Prometheus text format.
    let exp_resp = exporter_router(mgr.clone())
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), StatusCode::OK);

    // 3. Bind real 0600 Unix socket and exercise `sisyphus ctl` binary end-to-end.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let sock_path = tmp.path().join("sisyphus.sock");
        let listener = listen_unix(&sock_path).unwrap();
        let mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let admin_app = admin_router(state);
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, admin_app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.wait_for(|v| *v).await;
                })
                .await;
        });

        // `sisyphus ctl status --json`
        let sock_arg = sock_path.clone();
        let out = tokio::task::spawn_blocking(move || {
            Command::new(sisyphus_bin())
                .args(["ctl", "--socket"])
                .arg(&sock_arg)
                .args(["status", "--json"])
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let detail_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(detail_json["running"], true);

        // `sisyphus ctl pause` & `sisyphus ctl resume`
        let sock_arg = sock_path.clone();
        let pause_out = tokio::task::spawn_blocking(move || {
            Command::new(sisyphus_bin())
                .args(["ctl", "--socket"])
                .arg(&sock_arg)
                .arg("pause")
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(pause_out.status.success());
        assert!(!mgr.summary().running);

        let sock_arg = sock_path.clone();
        let resume_out = tokio::task::spawn_blocking(move || {
            Command::new(sisyphus_bin())
                .args(["ctl", "--socket"])
                .arg(&sock_arg)
                .arg("resume")
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(resume_out.status.success());
        assert!(mgr.summary().running);

        // `sisyphus ctl unit a/_b` (offline)
        let unit_out = Command::new(sisyphus_bin())
            .args(["ctl", "unit", "a/_b"])
            .output()
            .unwrap();
        assert!(unit_out.status.success());
        assert_eq!(
            String::from_utf8(unit_out.stdout).unwrap().trim(),
            "sisyphus-sync@a_s__b.service"
        );

        let _ = shutdown_tx.send(true);
        let _ = server_task.await;
    }

    // Sanity check listen_tcp helper as well.
    let _tcp = listen_tcp("127.0.0.1:0").unwrap();
}

#[tokio::test]
async fn legacy_local_backend_executes_script_and_updates_checkpoint_and_metrics() {
    let tmp = TempDir::new().unwrap();
    let marker = tmp.path().join("ran.txt");
    let script = tmp.path().join("sync.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$SISYPHUS_name:$LUG_name\" > \"{}\"\n",
            marker.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let ckpt = tmp.path().join("checkpoint.json");
    let cfg_path = tmp.path().join("config.local.kdl");
    fs::write(
        &cfg_path,
        format!(
            r#"
scheduler poll-interval="1s" concurrent-limit=1 checkpoint="{ckpt}"
repo "local-demo" {{ sync script="{script}" interval="1h" }}
"#,
            ckpt = ckpt.display(),
            script = script.display(),
        ),
    )
    .unwrap();

    let cfg = Config::load_file(&cfg_path, &CliOverrides::default()).unwrap();
    let mgr = Manager::new_local(cfg, vec![cfg_path], CliOverrides::default());

    // Launch local worker.
    mgr.reconcile_once().await.unwrap();

    // Poll until completion arrives (fast script < 1s).
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        mgr.reconcile_once().await.unwrap();
        if mgr.metrics().success_sync_count("local-demo") == 1 {
            break;
        }
    }

    assert_eq!(mgr.metrics().success_sync_count("local-demo"), 1);
    assert_eq!(mgr.metrics().fail_sync_count("local-demo"), 0);
    assert_eq!(fs::read_to_string(&marker).unwrap().trim(), "local-demo:");
    assert!(ckpt.exists());
}

#[test]
fn record_cli_writes_durable_json_with_decoded_worker_and_outcome() {
    let tmp = TempDir::new().unwrap();
    let runs_dir = tmp.path().join("runs");

    let out = Command::new(sisyphus_bin())
        .args(["record", "--no-dbus", "--runs-dir"])
        .arg(&runs_dir)
        .args(["--unit", "sisyphus-sync@a_s__b.service", "a_s__b"])
        .env("INVOCATION_ID", "0123456789abcdef0123456789abcdef")
        .env("SERVICE_RESULT", "exit-code")
        .env("EXIT_CODE", "exited")
        .env("EXIT_STATUS", "42")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let pending = load_pending(&runs_dir).unwrap();
    assert_eq!(pending.len(), 1);
    let rec = &pending[0].record;
    assert_eq!(rec.worker, "a/_b");
    assert_eq!(rec.instance, "a_s__b");
    assert_eq!(rec.invocation_id, "0123456789abcdef0123456789abcdef");
    assert_eq!(rec.exit_status, 42);
    assert_eq!(rec.outcome, Outcome::Fail);
}

#[tokio::test]
async fn summary_exposes_running_state_after_timeout_and_preserves_last_success_metric() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "s3-heavy" { sync script="/bin/true" interval="1h" max-attempts=2 retry-interval="30s" }
repo "ubuntu-cdimage" {
    sync external
    serve redir target="{scheme}://ftp.sjtu.edu.cn/ubuntu-cd"
}
"#,
    );

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();

    // 1. Initial successful run sets LastFinished / last_success_timestamp_seconds.
    mgr.reconcile_once().await.unwrap();
    let inv1 = fake
        .unit_invocation_id("sisyphus-sync@s3-heavy.service")
        .unwrap();
    fake.finish_unit(
        "sisyphus-sync@s3-heavy.service",
        "success",
        "exited",
        0,
        false,
    );
    let rec1 = make_record(
        &inv1,
        "sisyphus-sync@s3-heavy.service",
        "s3-heavy",
        "s3-heavy",
        "success",
        "exited",
        0,
        Outcome::Success,
    );
    let ok_finish = rec1.finish_time;
    write_record(&runs, &rec1).unwrap();
    mgr.reconcile_once().await.unwrap();

    let st_ok = &mgr.summary().worker_status["s3-heavy"];
    assert!(st_ok.result);
    assert!(st_ok.idle);
    assert_eq!(st_ok.state, "idle");
    assert_eq!(st_ok.last_outcome, Some(Outcome::Success));
    assert_eq!(st_ok.last_finished, ok_finish);

    // 2. Manual trigger fails with timeout (exit 124) -> Result=false, LastOutcome=timeout,
    //    LastFinished remains ok_finish, and Prometheus last_success metric stays non-zero!
    mgr.trigger_worker("s3-heavy", false).await.unwrap();
    let inv2 = fake
        .unit_invocation_id("sisyphus-sync@s3-heavy.service")
        .unwrap();
    fake.finish_unit(
        "sisyphus-sync@s3-heavy.service",
        "exit-code",
        "exited",
        124,
        false,
    );
    let rec2 = make_record(
        &inv2,
        "sisyphus-sync@s3-heavy.service",
        "s3-heavy",
        "s3-heavy",
        "exit-code",
        "exited",
        124,
        Outcome::Timeout,
    );
    let fail_finish = rec2.finish_time;
    write_record(&runs, &rec2).unwrap();
    mgr.reconcile_once().await.unwrap();

    let st_fail = &mgr.summary().worker_status["s3-heavy"];
    assert!(!st_fail.result);
    assert!(st_fail.idle);
    assert_eq!(st_fail.state, "idle");
    assert_eq!(st_fail.last_outcome, Some(Outcome::Timeout));
    assert_eq!(st_fail.last_finished, ok_finish);
    assert_eq!(st_fail.last_attempt_finished, Some(fail_finish));
    assert_eq!(st_fail.consecutive_failures, 1);

    let metrics_text = mgr.metrics().encode_text().unwrap();
    let expected_metric_prefix =
        "sisyphus_worker_last_success_timestamp_seconds{worker=\"s3-heavy\"} ";
    let metric_line = metrics_text
        .lines()
        .find(|l| l.starts_with(expected_metric_prefix))
        .expect("last_success_timestamp metric present");
    let ts_val: f64 = metric_line
        .strip_prefix(expected_metric_prefix)
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        ts_val > 1_000_000_000.0,
        "last_success_timestamp_seconds must not reset to 0 on failure (got {ts_val})"
    );

    // 3. Re-trigger while previously failed -> summary reports State="running", Idle=false,
    //    Result=false, CurrentStartTime=Some(...), LastOutcome=Some(Timeout).
    mgr.trigger_worker("s3-heavy", false).await.unwrap();
    let st_running = &mgr.summary().worker_status["s3-heavy"];
    assert!(!st_running.result);
    assert!(!st_running.idle);
    assert_eq!(st_running.state, "running");
    assert_eq!(st_running.last_outcome, Some(Outcome::Timeout));
    assert!(st_running.current_start_time.is_some());
    assert_eq!(st_running.last_finished, ok_finish);
    assert_eq!(st_running.last_attempt_finished, Some(fail_finish));
    assert_eq!(st_running.redirect_target, None);

    // 4. External redirect repo exposes its RedirectTarget so frontends can resolve
    //    real sync status from mirror-ftp (e.g. ftp.sjtu.edu.cn/ubuntu-cd).
    let st_ext = &mgr.summary().worker_status["ubuntu-cdimage"];
    assert_eq!(
        st_ext.redirect_target.as_deref(),
        Some("{scheme}://ftp.sjtu.edu.cn/ubuntu-cd")
    );
}

#[tokio::test]
async fn calendar_sync_interval_schedules_on_elapsed_boundary_and_waits_for_next() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "cal-due" { sync script="/bin/true" interval="daily UTC" max-attempts=1 retry-interval="5s" }
repo "cal-future" { sync script="/bin/true" interval="2199-01-01 00:00:00 UTC" }
"#,
    );

    // Seed `cal-due` with a last_invoke_time from 2 days ago (so a daily UTC boundary passed)
    // and `cal-future` with a recent timestamp (next occurrence is in 2199).
    let two_days_ago = Utc::now() - ChronoDuration::days(2);
    let recent = Utc::now() - ChronoDuration::seconds(5);
    fs::write(
        tmp.path().join("checkpoint.json"),
        serde_json::json!({
            "worker_info": {
                "cal-due": { "last_invoke_time": two_days_ago, "last_finished": two_days_ago, "result": true },
                "cal-future": { "last_invoke_time": recent, "last_finished": recent, "result": true }
            }
        })
        .to_string(),
    )
    .unwrap();

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();

    // Check admin detail exposes normalized calendar spec, interval_secs=0, and next_run_at.
    let detail_due = mgr.get_worker("cal-due").unwrap();
    assert_eq!(detail_due.interval, "*-*-* 00:00:00 UTC");
    assert_eq!(detail_due.interval_secs, 0);
    assert_eq!(detail_due.retry_interval, "5s");
    assert!(detail_due.next_run_at.is_some());

    let detail_future = mgr.get_worker("cal-future").unwrap();
    assert_eq!(detail_future.interval, "2199-01-01 00:00:00 UTC");
    assert_eq!(detail_future.interval_secs, 0);

    // Prometheus gauge reports 0 for calendar-scheduled workers.
    let metrics_text = mgr.metrics().encode_text().unwrap();
    assert!(metrics_text.contains("sisyphus_worker_interval_seconds{worker=\"cal-due\"} 0"));

    // Tick 1: `cal-due` is due and launches; `cal-future` waits until 2199.
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.started_units(), vec!["sisyphus-sync@cal-due.service"]);

    // Complete `cal-due` -> next_run_at moves past today's UTC midnight, so Tick 2 does not re-launch.
    let inv = fake
        .unit_invocation_id("sisyphus-sync@cal-due.service")
        .unwrap();
    fake.finish_unit(
        "sisyphus-sync@cal-due.service",
        "success",
        "exited",
        0,
        false,
    );
    write_record(
        &runs,
        &make_record(
            &inv,
            "sisyphus-sync@cal-due.service",
            "cal-due",
            "cal-due",
            "success",
            "exited",
            0,
            Outcome::Success,
        ),
    )
    .unwrap();
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.started_units().len(), 1);
    let after_detail = mgr.get_worker("cal-due").unwrap();
    assert!(after_detail.next_run_at.unwrap() > Utc::now());
}

#[tokio::test]
async fn does_not_readopt_consumed_or_deactivating_unit_after_runlog_record() {
    let tmp = TempDir::new().unwrap();
    let (cfg, cfg_path, runs) = systemd_config(
        tmp.path(),
        r#"
repo "alpha" { sync script="/bin/true" interval="1h" }
repo "beta" { sync script="/bin/true" interval="1h" }
"#,
    );

    let fake = Arc::new(FakeSystemdClient::new());
    let mgr =
        Manager::new_systemd(cfg, vec![cfg_path], CliOverrides::default(), fake.clone()).unwrap();

    // Launch alpha and beta.
    mgr.reconcile_once().await.unwrap();
    let inv_alpha = fake
        .unit_invocation_id("sisyphus-sync@alpha.service")
        .unwrap();

    // ExecStopPost writes the RunRecord while systemd still reports the unit as `deactivating`.
    fake.with_state(|st| {
        let u = st.units.get_mut("sisyphus-sync@alpha.service").unwrap();
        u.active_state = "deactivating".to_owned();
        u.sub_state = "stop-post".to_owned();
    });
    write_record(
        &runs,
        &make_record(
            &inv_alpha,
            "sisyphus-sync@alpha.service",
            "alpha",
            "alpha",
            "success",
            "exited",
            0,
            Outcome::Success,
        ),
    )
    .unwrap();

    // Tick 1: consumes RunRecord -> alpha completes with Success and clears outstanding.
    mgr.reconcile_once().await.unwrap();
    let d1 = mgr.get_worker("alpha").unwrap();
    assert_eq!(d1.state, "idle");
    assert_eq!(d1.last_outcome, Some(Outcome::Success));
    assert_eq!(d1.consecutive_failures, 0);

    // Tick 2: systemd is STILL reporting the consumed invocation in `deactivating` (or even
    // briefly `active` before teardown). Must NOT re-adopt it!
    mgr.reconcile_once().await.unwrap();
    let d2 = mgr.get_worker("alpha").unwrap();
    assert_eq!(d2.state, "idle");
    assert!(!d2.running);
    assert!(!d2.stopping);
    assert!(d2.invocation_id.is_none());

    // Tick 3: unit unloads cleanly; even past record_missing_grace, alpha stays Success (never Unknown).
    fake.unload_unit("sisyphus-sync@alpha.service");
    mgr.reconcile_once().await.unwrap();
    let d3 = mgr.get_worker("alpha").unwrap();
    assert_eq!(d3.state, "idle");
    assert_eq!(d3.last_outcome, Some(Outcome::Success));
    assert_eq!(d3.consecutive_failures, 0);
    let metrics_text = mgr.metrics().encode_text().unwrap();
    assert!(
        !metrics_text.contains("sisyphus_record_missing_total{worker=\"alpha\"}"),
        "must not emit record_missing for already-consumed deactivating unit: {metrics_text}"
    );

    // Also verify an untracked external unit already in `deactivating` is not adopted.
    let inv_beta = fake
        .unit_invocation_id("sisyphus-sync@beta.service")
        .unwrap();
    fake.finish_unit("sisyphus-sync@beta.service", "success", "exited", 0, false);
    write_record(
        &runs,
        &make_record(
            &inv_beta,
            "sisyphus-sync@beta.service",
            "beta",
            "beta",
            "success",
            "exited",
            0,
            Outcome::Success,
        ),
    )
    .unwrap();
    mgr.reconcile_once().await.unwrap();

    fake.insert_running_unit(
        "sisyphus-sync@beta.service",
        Some("ffffffffffffffffffffffffffffffff"),
    );
    fake.with_state(|st| {
        let u = st.units.get_mut("sisyphus-sync@beta.service").unwrap();
        u.active_state = "deactivating".to_owned();
        u.sub_state = "stop-sigterm".to_owned();
    });
    mgr.reconcile_once().await.unwrap();
    let db = mgr.get_worker("beta").unwrap();
    assert_eq!(db.state, "idle");
    assert!(db.invocation_id.is_none());
}

const A_UNIT: &str = "sisyphus-sync@a.service";
const B_UNIT: &str = "sisyphus-sync@b.service";

fn durable_config(tmp: &Path) -> Config {
    let (mut cfg, _, _) = systemd_config(
        tmp,
        r#"
template "timed" {
    sync script="/bin/true" interval="1h" timeout="1min" max-attempts=2 retry-interval="5min"
}
(timed)repo "a"
(timed)repo "b" { sync timeout="2min" }
"#,
    );
    cfg.scheduler.concurrent_limit = 1;
    cfg
}

fn manager(cfg: &Config, fake: &Arc<FakeSystemdClient>) -> Arc<Manager> {
    Manager::new_systemd(
        cfg.clone(),
        Vec::new(),
        CliOverrides::default(),
        fake.clone(),
    )
    .unwrap()
}

fn saved_attempt(cfg: &Config) -> OutstandingLaunch {
    load_checkpoint(cfg.scheduler.checkpoint.as_ref().unwrap())
        .unwrap()
        .unwrap()
        .worker_info["a"]
        .outstanding
        .clone()
        .unwrap()
}

fn expire_saved_deadline(cfg: &Config) {
    let path = cfg.scheduler.checkpoint.as_ref().unwrap();
    let mut ckpt = load_checkpoint(path).unwrap().unwrap();
    let out = ckpt
        .worker_info
        .get_mut("a")
        .unwrap()
        .outstanding
        .as_mut()
        .unwrap();
    out.deadline = Some(Utc::now() - ChronoDuration::seconds(1));
    save_checkpoint(path, &ckpt).unwrap();
}

#[test]
fn invalid_checkpoint_blocks_startup_for_both_backends() {
    let tmp = TempDir::new().unwrap();
    let cfg = durable_config(tmp.path());
    let path = cfg.scheduler.checkpoint.as_ref().unwrap();
    let fake = Arc::new(FakeSystemdClient::new());
    for unreadable in [false, true] {
        if unreadable {
            fs::remove_file(path).unwrap();
            fs::create_dir(path).unwrap();
        } else {
            fs::write(path, "bad checkpoint").unwrap();
        }
        assert!(
            Manager::new_systemd(
                cfg.clone(),
                Vec::new(),
                CliOverrides::default(),
                fake.clone()
            )
            .err()
            .unwrap()
            .contains("failed to load checkpoint")
        );
        let mut local = cfg.clone();
        local.executor.backend = Backend::Local;
        assert!(Manager::try_new_local(local, Vec::new(), CliOverrides::default()).is_err());
    }
    assert!(fake.started_units().is_empty());
}

#[tokio::test]
async fn failed_checkpoint_blocks_launch_and_record_ack_even_on_duplicate() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    cfg.repos.truncate(1);
    let path = cfg.scheduler.checkpoint.as_ref().unwrap();
    let runs = cfg.executor.systemd.runs_dir.as_ref().unwrap();
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    // A directory at the target reliably makes rename fail, including as root.
    fs::create_dir(path).unwrap();
    assert!(mgr.reconcile_once().await.is_err());
    assert!(fake.started_units().is_empty());
    fs::remove_dir(path).unwrap();
    mgr.reconcile_once().await.unwrap();
    let inv = fake.unit_invocation_id(A_UNIT).unwrap();
    fake.finish_unit(A_UNIT, "success", "exited", 0, false);
    let rec = make_record(
        &inv,
        A_UNIT,
        "a",
        "a",
        "success",
        "exited",
        0,
        Outcome::Success,
    );
    let file = write_record(runs, &rec).unwrap();
    fs::remove_file(path).unwrap();
    fs::create_dir(path).unwrap();
    for _ in 0..2 {
        assert!(mgr.reconcile_once().await.is_err());
        assert!(file.exists());
        assert_eq!(mgr.metrics().success_sync_count("a"), 1);
    }
    assert!(
        mgr.metrics()
            .encode_text()
            .unwrap()
            .contains("sisyphus_checkpoint_write_failures_total 3")
    );
    fs::remove_dir(path).unwrap();
    mgr.reconcile_once().await.unwrap();
    assert!(!file.exists());
    assert!(
        load_checkpoint(path).unwrap().unwrap().worker_info["a"]
            .consumed_invocations
            .contains(&inv)
    );
    write_record(runs, &rec).unwrap();
    let restarted = manager(&cfg, &fake);
    restarted.reconcile_once().await.unwrap();
    assert!(!file.exists());
    assert_eq!(restarted.metrics().success_sync_count("a"), 0);
}

#[test]
fn systemd_manager_requires_persistence_even_for_programmatic_configs() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    cfg.scheduler.checkpoint = None;
    let error = Manager::new_systemd(
        cfg,
        Vec::new(),
        CliOverrides::default(),
        Arc::new(FakeSystemdClient::new()),
    )
    .err()
    .unwrap();
    assert!(error.contains("scheduler.checkpoint"));
}

#[cfg(unix)]
#[tokio::test]
async fn unlink_failure_does_not_block_deadlines_or_recount_a_completion() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    cfg.scheduler.concurrent_limit = 2;
    let runs = cfg.executor.systemd.runs_dir.as_ref().unwrap();
    let fake = Arc::new(FakeSystemdClient::new());
    manager(&cfg, &fake).reconcile_once().await.unwrap();
    expire_saved_deadline(&cfg);
    let inv = fake.unit_invocation_id(B_UNIT).unwrap();
    fake.finish_unit(B_UNIT, "success", "exited", 0, false);
    let file = write_record(
        runs,
        &make_record(
            &inv,
            B_UNIT,
            "b",
            "b",
            "success",
            "exited",
            0,
            Outcome::Success,
        ),
    )
    .unwrap();
    fs::set_permissions(runs, fs::Permissions::from_mode(0o500)).unwrap();
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.stopped_units(), [A_UNIT]);
    // A privileged runner may still be allowed to unlink the file.
    if file.exists() {
        mgr.reconcile_once().await.unwrap();
        assert!(file.exists());
    }
    fs::set_permissions(runs, fs::Permissions::from_mode(0o700)).unwrap();
    mgr.reconcile_once().await.unwrap();
    assert_eq!(mgr.metrics().success_sync_count("b"), 1);
    assert!(!file.exists());
}

#[tokio::test]
async fn manual_trigger_upgrades_already_queued_schedule_without_retry() {
    let tmp = TempDir::new().unwrap();
    let cfg = durable_config(tmp.path());
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    assert!(mgr.trigger_worker("b", false).await.unwrap().queued);
    assert_eq!(mgr.detail().pending_queue, ["b"]);
    fake.finish_unit(A_UNIT, "success", "exited", 0, true);
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.started_units(), [A_UNIT, B_UNIT]);
    fake.finish_unit(B_UNIT, "exit-code", "exited", 1, true);
    mgr.reconcile_once().await.unwrap();
    assert!(!mgr.get_worker("b").unwrap().retrying);
    assert_eq!(mgr.metrics().fail_sync_count("b"), 1);
}

#[tokio::test]
async fn draining_attempt_reserves_slot_after_restart_until_timeout_completion() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    cfg.repos.remove(0);
    assert_eq!(mgr.reload_config(cfg.clone()).await.unwrap().draining, 1);
    drop(mgr);
    let restarted = manager(&cfg, &fake);
    restarted.reconcile_once().await.unwrap();
    assert_eq!(restarted.detail().active_workers, 1);
    assert!(restarted.get_worker("a").is_none());
    assert_eq!(restarted.detail().pending_queue, ["b"]);
    drop(restarted);
    expire_saved_deadline(&cfg);
    let restarted = manager(&cfg, &fake);
    restarted.reconcile_once().await.unwrap();
    assert_eq!(fake.stopped_units(), [A_UNIT]);
    assert_eq!(fake.started_units(), [A_UNIT]);
    assert_eq!(saved_attempt(&cfg).stop_reason, Some(StopReason::Timeout));
    restarted.reconcile_once().await.unwrap();
    assert_eq!(fake.started_units(), [A_UNIT, B_UNIT]);
    assert_eq!(restarted.detail().active_workers, 1);
    let saved = load_checkpoint(cfg.scheduler.checkpoint.as_ref().unwrap())
        .unwrap()
        .unwrap();
    assert!(!saved.worker_info.contains_key("a"));
}

#[tokio::test]
async fn deadlines_survive_reload_restart_exit_143_and_failed_persistence() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    assert_eq!(cfg.repos[1].sync.timeout, Some(TimeSpan::from_secs(120)));
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    let original = saved_attempt(&cfg);
    assert_eq!(original.timeout, Some(TimeSpan::from_secs(60)));
    assert_eq!(
        original.deadline,
        fake.with_state(|st| st.units[A_UNIT]
            .start_time
            .map(|s| s + ChronoDuration::seconds(60)))
    );
    cfg.repos[0].sync.timeout = None;
    mgr.reload_config(cfg.clone()).await.unwrap();
    assert_eq!(saved_attempt(&cfg), original);
    drop(mgr);
    expire_saved_deadline(&cfg);
    let mgr = manager(&cfg, &fake);
    let path = cfg.scheduler.checkpoint.as_ref().unwrap();
    fs::remove_file(path).unwrap();
    fs::create_dir(path).unwrap();
    assert!(mgr.reconcile_once().await.is_err());
    assert!(fake.stopped_units().is_empty());
    fs::remove_dir(path).unwrap();
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.stopped_units(), [A_UNIT]);
    assert_eq!(saved_attempt(&cfg).stop_reason, Some(StopReason::Timeout));
    assert_eq!(mgr.detail().active_workers, 1);
    assert_eq!(fake.started_units(), [A_UNIT]);
    drop(mgr);
    let inv = original.invocation_id.unwrap();
    fake.unload_unit(A_UNIT);
    write_record(
        cfg.executor.systemd.runs_dir.as_ref().unwrap(),
        &make_record(
            &inv,
            A_UNIT,
            "a",
            "a",
            "success",
            "exited",
            143,
            Outcome::Canceled,
        ),
    )
    .unwrap();
    let recovered = manager(&cfg, &fake);
    recovered.reconcile_once().await.unwrap();
    let detail = recovered.get_worker("a").unwrap();
    assert_eq!(detail.last_outcome, Some(Outcome::Timeout));
    assert!(detail.retrying);
    assert_eq!(detail.current_attempt, 1);
    assert_eq!(fake.started_units(), [A_UNIT, B_UNIT]);
}

#[tokio::test]
async fn finished_while_down_precedes_expired_deadline_and_persisted_stop() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    cfg.repos.truncate(1);
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    let inv = fake.unit_invocation_id(A_UNIT).unwrap();
    drop(mgr);
    fake.finish_unit(A_UNIT, "success", "exited", 0, false);
    let mut rec = make_record(
        &inv,
        A_UNIT,
        "a",
        "a",
        "success",
        "exited",
        0,
        Outcome::Success,
    );
    let path = cfg.scheduler.checkpoint.as_ref().unwrap();
    let mut ckpt = load_checkpoint(path).unwrap().unwrap();
    let out = ckpt
        .worker_info
        .get_mut("a")
        .unwrap()
        .outstanding
        .as_mut()
        .unwrap();
    let now = Utc::now();
    out.requested_at = now - ChronoDuration::minutes(3);
    out.deadline = Some(now - ChronoDuration::minutes(2));
    rec.finish_time = now - ChronoDuration::minutes(1);
    rec.start_time = Some(out.requested_at);
    // The record arrives late; actual exit was before a racing stop request.
    out.stop_reason = Some(StopReason::Timeout);
    out.stop_requested_at = Some(now);
    save_checkpoint(path, &ckpt).unwrap();
    write_record(cfg.executor.systemd.runs_dir.as_ref().unwrap(), &rec).unwrap();
    let recovered = manager(&cfg, &fake);
    recovered.reconcile_once().await.unwrap();
    assert_eq!(
        recovered.get_worker("a").unwrap().last_outcome,
        Some(Outcome::Success)
    );
    assert!(fake.stopped_units().is_empty());
}

#[tokio::test]
async fn replacement_without_old_record_keeps_slot_and_uses_its_own_deadline() {
    let tmp = TempDir::new().unwrap();
    let cfg = durable_config(tmp.path());
    let fake = Arc::new(FakeSystemdClient::new());
    manager(&cfg, &fake).reconcile_once().await.unwrap();
    expire_saved_deadline(&cfg);
    let old_id = saved_attempt(&cfg).invocation_id.unwrap();
    let new_id = fake.insert_running_unit(A_UNIT, Some("replacement"));
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    let out = saved_attempt(&cfg);
    assert_eq!(out.invocation_id.as_deref(), Some(new_id.as_str()));
    assert_eq!(
        out.deadline,
        fake.with_state(|st| st.units[A_UNIT]
            .start_time
            .map(|s| s + ChronoDuration::minutes(1)))
    );
    assert_eq!(out.stop_reason, None);
    assert!(!out.scheduled);
    assert!(fake.stopped_units().is_empty());
    assert_eq!(fake.started_units(), [A_UNIT]);
    assert_eq!(mgr.detail().active_workers, 1);
    assert!(!mgr.get_worker("a").unwrap().retrying);

    // A late old record must never release the replacement's slot.
    let runs = cfg.executor.systemd.runs_dir.as_ref().unwrap();
    write_record(
        runs,
        &make_record(
            &old_id,
            A_UNIT,
            "a",
            "a",
            "exit-code",
            "exited",
            1,
            Outcome::Fail,
        ),
    )
    .unwrap();
    mgr.reconcile_once().await.unwrap();
    assert_eq!(saved_attempt(&cfg), out);
    fake.finish_unit(A_UNIT, "success", "exited", 0, false);
    write_record(
        runs,
        &make_record(
            &new_id,
            A_UNIT,
            "a",
            "a",
            "success",
            "exited",
            0,
            Outcome::Success,
        ),
    )
    .unwrap();
    mgr.reconcile_once().await.unwrap();
    assert_eq!(
        mgr.get_worker("a").unwrap().last_outcome,
        Some(Outcome::Success)
    );
    assert_eq!(mgr.metrics().success_sync_count("a"), 1);
    assert_eq!(fake.started_units(), [A_UNIT, B_UNIT]);
}

#[tokio::test]
async fn replacement_already_over_its_own_budget_is_stopped_on_recovery() {
    let tmp = TempDir::new().unwrap();
    let cfg = durable_config(tmp.path());
    let fake = Arc::new(FakeSystemdClient::new());
    manager(&cfg, &fake).reconcile_once().await.unwrap();
    fake.insert_running_unit(A_UNIT, Some("replacement"));
    fake.with_state(|st| {
        st.units.get_mut(A_UNIT).unwrap().start_time = Some(Utc::now() - ChronoDuration::minutes(2))
    });
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.stopped_units(), [A_UNIT]);
    let out = saved_attempt(&cfg);
    assert_eq!(out.invocation_id.as_deref(), Some("replacement"));
    assert_eq!(out.stop_reason, Some(StopReason::Timeout));
}

#[tokio::test]
async fn expired_invocation_must_not_stop_replacement() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    cfg.repos.truncate(1);
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    drop(mgr);
    let path = cfg.scheduler.checkpoint.as_ref().unwrap();
    let mut ckpt = load_checkpoint(path).unwrap().unwrap();
    let out = ckpt
        .worker_info
        .get_mut("a")
        .unwrap()
        .outstanding
        .as_mut()
        .unwrap();
    out.deadline = Some(Utc::now());
    out.stop_reason = Some(StopReason::Timeout);
    let old = out.invocation_id.clone().unwrap();
    save_checkpoint(path, &ckpt).unwrap();
    fake.insert_running_unit(A_UNIT, Some("replacement"));
    let recovered = manager(&cfg, &fake);
    recovered.reconcile_once().await.unwrap();
    assert!(fake.stopped_units().is_empty());
    assert_eq!(recovered.detail().active_workers, 1);
    assert_eq!(fake.started_units(), [A_UNIT]);
    write_record(
        cfg.executor.systemd.runs_dir.as_ref().unwrap(),
        &make_record(
            &old,
            A_UNIT,
            "a",
            "a",
            "success",
            "exited",
            143,
            Outcome::Canceled,
        ),
    )
    .unwrap();
    recovered.reconcile_once().await.unwrap();
    assert_eq!(recovered.detail().active_workers, 1);
    let replacement = saved_attempt(&cfg);
    assert_eq!(replacement.invocation_id.as_deref(), Some("replacement"));
    assert_eq!(replacement.stop_reason, None);
    assert!(!replacement.scheduled);
    assert!(fake.stopped_units().is_empty());
}

#[tokio::test]
async fn enqueued_start_does_not_bind_previous_terminal_unit_or_expire_during_dependencies() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    cfg.executor.systemd.record_missing_grace = TimeSpan::ZERO;
    let fake = Arc::new(FakeSystemdClient::new());
    fake.push_start_hook(|unit, st| {
        st.units.insert(
            unit.to_owned(),
            UnitState {
                name: unit.to_owned(),
                active_state: "inactive".into(),
                job_pending: true,
                invocation_id: "previous".into(),
                exit_time: Some(Utc::now() - ChronoDuration::hours(1)),
                ..Default::default()
            },
        );
        Ok(())
    });
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    mgr.reconcile_once().await.unwrap();
    let out = saved_attempt(&cfg);
    assert_eq!(out.invocation_id, None);
    assert_eq!(out.missing_since, None);
    assert_eq!(out.deadline, None);
    assert_eq!(fake.started_units(), [A_UNIT]);
    fake.insert_running_unit(A_UNIT, Some("fresh"));
    mgr.reconcile_once().await.unwrap();
    let out = saved_attempt(&cfg);
    assert_eq!(out.invocation_id.as_deref(), Some("fresh"));
    assert!(out.scheduled && out.deadline.is_some());
}

#[tokio::test]
async fn lost_start_reply_does_not_release_a_possibly_active_reservation() {
    let tmp = TempDir::new().unwrap();
    let cfg = durable_config(tmp.path());
    let fake = Arc::new(FakeSystemdClient::new());
    fake.push_start_hook(|unit, _| {
        Err(SystemdError::Timeout {
            unit: unit.to_owned(),
            action: "start",
        })
    });
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.started_units(), [A_UNIT]);
    assert!(saved_attempt(&cfg).invocation_id.is_none());
    fake.insert_running_unit(A_UNIT, Some("late"));
    mgr.reconcile_once().await.unwrap();
    assert_eq!(saved_attempt(&cfg).invocation_id.as_deref(), Some("late"));
    assert_eq!(mgr.detail().active_workers, 1);
}

#[tokio::test]
async fn restart_waits_for_asynchronous_stop_and_launches_once_as_manual() {
    let tmp = TempDir::new().unwrap();
    let cfg = durable_config(tmp.path());
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    let old = saved_attempt(&cfg).invocation_id;
    fake.push_list_hook(|st| {
        let stopping = st.units.get_mut(A_UNIT).unwrap();
        stopping.active_state = "deactivating".into();
        stopping.job_pending = true;
    });
    assert!(mgr.restart_worker("a", false).await.unwrap().queued);
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.started_units(), [A_UNIT]);
    assert_eq!(fake.stopped_units(), [A_UNIT]);
    fake.with_state(|st| st.units.get_mut(A_UNIT).unwrap().job_pending = false);
    fake.finish_unit(A_UNIT, "success", "killed", 15, true);
    mgr.reconcile_once().await.unwrap();
    mgr.reconcile_once().await.unwrap();
    assert_eq!(fake.started_units(), [A_UNIT, A_UNIT]);
    let out = saved_attempt(&cfg);
    assert_ne!(out.invocation_id, old);
    assert!(!out.scheduled);
}

#[tokio::test]
async fn deadline_falls_back_to_requested_at_and_replays_stop_after_crash() {
    let tmp = TempDir::new().unwrap();
    let cfg = durable_config(tmp.path());
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    fake.insert_running_unit(A_UNIT, None);
    fake.with_state(|st| st.units.get_mut(A_UNIT).unwrap().start_time = None);
    mgr.reconcile_once().await.unwrap();
    let path = cfg.scheduler.checkpoint.as_ref().unwrap();
    let mut ckpt = load_checkpoint(path).unwrap().unwrap();
    let out = ckpt
        .worker_info
        .get_mut("a")
        .unwrap()
        .outstanding
        .as_mut()
        .unwrap();
    assert_eq!(
        out.deadline,
        Some(out.requested_at + ChronoDuration::minutes(1))
    );
    out.stop_reason = Some(StopReason::Timeout);
    out.stop_requested_at = Some(Utc::now());
    save_checkpoint(path, &ckpt).unwrap();
    drop(mgr);
    let restarted = manager(&cfg, &fake);
    restarted.reconcile_once().await.unwrap();
    assert_eq!(fake.stopped_units(), [A_UNIT]);
    restarted.reconcile_once().await.unwrap();
    let detail = restarted.get_worker("a").unwrap();
    assert_eq!(detail.last_outcome, Some(Outcome::Timeout));
    assert!(!detail.retrying, "adopted launches remain manual");
}

#[tokio::test]
async fn reload_prunes_disabled_worker_but_keeps_unchanged_counters() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    mgr.reconcile_once().await.unwrap();
    fake.finish_unit(A_UNIT, "success", "exited", 0, true);
    mgr.reconcile_once().await.unwrap();
    fake.finish_unit(B_UNIT, "success", "exited", 0, true);
    mgr.reconcile_once().await.unwrap();
    cfg.repos[0].sync.enabled = false;
    cfg.log_level = LogLevel::Debug;
    cfg.executor.systemd.stop_on_exit = true;
    cfg.executor.systemd.record_missing_grace = TimeSpan::from_secs(30);
    let result = mgr.reload_config(cfg).await.unwrap();
    for field in ["log_level", "stop_on_exit", "record_missing_grace"] {
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains(field) && w.contains("restart required"))
        );
    }
    let text = mgr.metrics().encode_text().unwrap();
    assert!(!text.contains(r#"worker="a""#));
    assert!(text.contains(r#"success_sync{worker="b"} 1"#));
}

async fn wait_until(condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition not reached");
}

#[tokio::test]
async fn stream_closure_resubscribes_and_relists_then_reload_resets_poll_timer() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    cfg.scheduler.poll_interval = TimeSpan::from_secs(120);
    cfg.repos.truncate(1);
    let fake = Arc::new(FakeSystemdClient::new());
    let mgr = manager(&cfg, &fake);
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.run(rx).await }
    });
    wait_until(|| fake.with_state(|st| !st.subscribers.is_empty())).await;
    fake.with_state(|st| st.subscribers.clear());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        fake.with_state(|st| st.subscribers.is_empty()),
        "reconnect should back off"
    );
    fake.finish_unit(A_UNIT, "success", "exited", 0, true);
    wait_until(|| {
        fake.with_state(|st| !st.subscribers.is_empty())
            && mgr.metrics().success_sync_count("a") == 1
    })
    .await;
    // Count periodic reconciles, not just the immediate reload wakeup.
    cfg.scheduler.poll_interval = TimeSpan::from_micros(25_000);
    mgr.reload_config(cfg).await.unwrap();
    for _ in 0..3 {
        fake.push_list_hook(|_| {});
    }
    wait_until(|| fake.with_state(|st| st.list_hooks.is_empty())).await;
    shutdown.send(true).unwrap();
    task.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn local_attempt_deadline_and_shutdown_reap_children() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = durable_config(tmp.path());
    cfg.executor.backend = Backend::Local;
    cfg.scheduler.poll_interval = TimeSpan::from_secs(120);
    for r in &mut cfg.repos {
        r.sync.script = Some("sleep".to_owned());
        r.sync.args = vec!["60".to_owned()];
        r.sync.max_attempts = Some(1);
    }
    cfg.repos[0].sync.timeout = Some(TimeSpan::from_micros(200_000));
    let mgr = Manager::try_new_local(cfg.clone(), Vec::new(), CliOverrides::default()).unwrap();
    let (shutdown, rx) = watch::channel(false);
    let task = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.run(rx).await }
    });
    wait_until(|| mgr.get_worker("a").unwrap().running).await;
    let out = saved_attempt(&cfg);
    assert_eq!(
        out.deadline,
        mgr.get_worker("a")
            .unwrap()
            .current_start_time
            .map(|start| start + ChronoDuration::milliseconds(200))
    );
    wait_until(|| mgr.get_worker("b").unwrap().running).await;
    assert_eq!(
        mgr.get_worker("a").unwrap().last_outcome,
        Some(Outcome::Timeout)
    );
    shutdown.send(true).unwrap();
    task.await.unwrap();
    assert_eq!(mgr.detail().active_workers, 0);
    assert_eq!(
        mgr.get_worker("b").unwrap().last_outcome,
        Some(Outcome::Canceled)
    );
}

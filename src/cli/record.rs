use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use clap::Args;

use crate::runlog::{RunRecord, write_record};
use crate::systemd::{UnitState, classify_outcome, decode_instance};

#[derive(Debug, Args)]
pub struct RecordArgs {
    /// Directory where durable JSON completion records are written.
    #[arg(long = "runs-dir", value_name = "DIR")]
    pub runs_dir: PathBuf,

    /// Full systemd unit name (e.g. from `--unit %n`).
    #[arg(long = "unit", value_name = "UNIT")]
    pub unit: String,

    /// Systemd-encoded instance string (e.g. `%i`).
    #[arg(value_name = "INSTANCE")]
    pub instance: String,

    /// Optional explicit invocation ID override (defaults to `$INVOCATION_ID` or D-Bus).
    #[arg(long = "invocation-id", value_name = "ID")]
    pub invocation_id: Option<String>,

    /// Optional explicit service result override (defaults to `$SERVICE_RESULT` or D-Bus).
    #[arg(long = "service-result", value_name = "RESULT")]
    pub service_result: Option<String>,

    /// Optional explicit exit code override (defaults to `$EXIT_CODE` or D-Bus).
    #[arg(long = "exit-code", value_name = "CODE")]
    pub exit_code: Option<String>,

    /// Optional explicit numeric exit status override (defaults to `$EXIT_STATUS` or D-Bus).
    #[arg(long = "exit-status", value_name = "STATUS")]
    pub exit_status: Option<i32>,

    /// Skip querying systemd D-Bus for timing and cgroup accounting counters.
    #[arg(long = "no-dbus")]
    pub no_dbus: bool,
}

#[cfg(target_os = "linux")]
async fn query_unit_best_effort(unit: &str) -> Option<UnitState> {
    use crate::systemd::SystemdClient;
    use crate::systemd::dbus::DbusSystemdClient;

    let fut = async {
        let client = DbusSystemdClient::connect_system().await.ok()?;
        client.get_unit_state(unit).await.ok().flatten()
    };
    tokio::time::timeout(Duration::from_secs(3), fut)
        .await
        .ok()
        .flatten()
}

#[cfg(not(target_os = "linux"))]
async fn query_unit_best_effort(_unit: &str) -> Option<UnitState> {
    None
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

pub async fn run(args: RecordArgs) -> Result<(), String> {
    let dbus_state = if args.no_dbus {
        None
    } else {
        query_unit_best_effort(&args.unit).await
    };

    let worker = decode_instance(&args.instance).unwrap_or_else(|_| args.instance.clone());

    let invocation_id = args
        .invocation_id
        .or_else(|| env_non_empty("INVOCATION_ID"))
        .or_else(|| {
            dbus_state
                .as_ref()
                .map(|s| s.invocation_id.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    let service_result = args
        .service_result
        .or_else(|| env_non_empty("SERVICE_RESULT"))
        .or_else(|| {
            dbus_state
                .as_ref()
                .map(|s| s.result.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_owned());

    let exit_code = args
        .exit_code
        .or_else(|| env_non_empty("EXIT_CODE"))
        .or_else(|| {
            dbus_state
                .as_ref()
                .map(|s| s.exec_main_code.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();

    let exit_status = args
        .exit_status
        .or_else(|| env_non_empty("EXIT_STATUS").and_then(|v| v.parse::<i32>().ok()))
        .or_else(|| dbus_state.as_ref().map(|s| s.exec_main_status))
        .unwrap_or(0);

    let start_time = dbus_state.as_ref().and_then(|s| s.start_time);
    let finish_time = dbus_state
        .as_ref()
        .and_then(|s| s.exit_time)
        .unwrap_or_else(Utc::now);

    let duration_ns = start_time
        .and_then(|s| (finish_time - s).num_nanoseconds())
        .and_then(|ns| u64::try_from(ns).ok())
        .unwrap_or(0);

    let outcome = classify_outcome(&service_result, &exit_code, exit_status, false);

    let record = RunRecord {
        invocation_id,
        unit_name: args.unit,
        instance: args.instance,
        worker,
        service_result,
        exit_code,
        exit_status,
        outcome,
        start_time,
        finish_time,
        duration_ns,
        cpu_usage_nsec: dbus_state.as_ref().map(|s| s.cpu_usage_nsec).unwrap_or(0),
        io_read_bytes: dbus_state.as_ref().map(|s| s.io_read_bytes).unwrap_or(0),
        io_write_bytes: dbus_state.as_ref().map(|s| s.io_write_bytes).unwrap_or(0),
        memory_peak_bytes: dbus_state
            .as_ref()
            .map(|s| s.memory_peak.max(s.memory_current))
            .unwrap_or(0),
    };

    write_record(&args.runs_dir, &record)
        .map_err(|err| format!("failed to write runlog: {err}"))?;
    Ok(())
}

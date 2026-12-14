use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tracing::debug;
use zbus::fdo::PropertiesProxy;
use zbus::names::InterfaceName;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, proxy};

use super::{
    BoxFuture, SystemdClient, SystemdError, UnitState, exec_main_code_from_dbus,
    matches_unit_pattern, read_cgroup_memory_anon,
};

const CGROUP_V2_ROOT: &str = "/sys/fs/cgroup";

const SYSTEMD_DEST: &str = "org.freedesktop.systemd1";
const UNIT_IFACE: &str = "org.freedesktop.systemd1.Unit";
const SERVICE_IFACE: &str = "org.freedesktop.systemd1.Service";

const DEFAULT_ENQUEUE_TIMEOUT: Duration = Duration::from_secs(5);

type ListedUnit = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

#[proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait SystemdManager {
    fn start_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<OwnedObjectPath>;
    fn reset_failed_unit(&self, name: &str) -> zbus::Result<()>;
    fn get_unit(&self, name: &str) -> zbus::Result<OwnedObjectPath>;
    fn list_units_by_patterns(
        &self,
        states: &[&str],
        patterns: &[&str],
    ) -> zbus::Result<Vec<ListedUnit>>;
    fn subscribe(&self) -> zbus::Result<()>;

    #[zbus(signal)]
    fn job_removed(
        &self,
        id: u32,
        job: OwnedObjectPath,
        unit: String,
        result: String,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    fn unit_new(&self, id: String, unit: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    fn unit_removed(&self, id: String, unit: OwnedObjectPath) -> zbus::Result<()>;

    #[zbus(signal)]
    fn reloading(&self, active: bool) -> zbus::Result<()>;
}

/// Pure-Rust systemd D-Bus client talking to the system bus (`/run/dbus/system_bus_socket`).
#[derive(Clone)]
pub struct DbusSystemdClient {
    conn: Arc<RwLock<Connection>>,
    start_timeout: Duration,
    stop_timeout: Duration,
}

impl DbusSystemdClient {
    pub async fn connect_system() -> Result<Self, SystemdError> {
        let conn = Connection::system()
            .await
            .map_err(|e| SystemdError::Dbus(format!("failed to connect to system D-Bus: {e}")))?;
        let manager = SystemdManagerProxy::new(&conn).await.map_err(|e| {
            SystemdError::Dbus(format!("failed to create systemd manager proxy: {e}"))
        })?;
        if let Err(err) = manager.subscribe().await {
            debug!(error = %err, "systemd Manager.Subscribe failed (non-fatal if read-only)");
        }
        Ok(Self {
            conn: Arc::new(RwLock::new(conn)),
            start_timeout: DEFAULT_ENQUEUE_TIMEOUT,
            stop_timeout: DEFAULT_ENQUEUE_TIMEOUT,
        })
    }

    /// Bound the start (including best-effort reset) and stop RPCs, not job execution.
    pub fn with_timeouts(mut self, start_timeout: Duration, stop_timeout: Duration) -> Self {
        self.start_timeout = start_timeout;
        self.stop_timeout = stop_timeout;
        self
    }

    fn connection(&self) -> Connection {
        self.conn
            .read()
            .expect("D-Bus connection lock poisoned")
            .clone()
    }

    async fn manager(conn: &Connection) -> Result<SystemdManagerProxy<'static>, SystemdError> {
        SystemdManagerProxy::new(conn)
            .await
            .map_err(|e| SystemdError::Dbus(e.to_string()))
    }

    async fn fetch_unit_state_at_path(
        conn: &Connection,
        unit: &str,
        path: OwnedObjectPath,
    ) -> Result<UnitState, SystemdError> {
        let props = PropertiesProxy::builder(conn)
            .destination(SYSTEMD_DEST)
            .map_err(|e| SystemdError::Dbus(e.to_string()))?
            .path(path)
            .map_err(|e| SystemdError::Dbus(e.to_string()))?
            .build()
            .await
            .map_err(|e| SystemdError::Dbus(e.to_string()))?;

        let unit_iface = InterfaceName::from_static_str(UNIT_IFACE)
            .expect("static systemd unit interface name is valid");
        let service_iface = InterfaceName::from_static_str(SERVICE_IFACE)
            .expect("static systemd service interface name is valid");

        let unit_props = props
            .get_all(unit_iface)
            .await
            .map_err(|e| SystemdError::Dbus(format!("GetAll(Unit) for {unit}: {e}")))?;
        let service_props = props
            .get_all(service_iface)
            .await
            .map_err(|e| SystemdError::Dbus(format!("GetAll(Service) for {unit}: {e}")))?;

        let exec_start_us = get_u64(&service_props, "ExecMainStartTimestamp");
        let active_enter_us = get_u64(&unit_props, "ActiveEnterTimestamp");
        let start_us = if exec_start_us > 0 {
            exec_start_us
        } else {
            active_enter_us
        };

        let exec_exit_us = get_u64(&service_props, "ExecMainExitTimestamp");
        let inactive_enter_us = get_u64(&unit_props, "InactiveEnterTimestamp");
        let exit_us = if exec_exit_us > 0 {
            exec_exit_us
        } else {
            inactive_enter_us
        };

        let raw_code = get_i32(&service_props, "ExecMainCode");
        let exec_main_status = get_i32(&service_props, "ExecMainStatus");
        let memory_current = get_u64(&service_props, "MemoryCurrent");
        let control_group = get_string(&service_props, "ControlGroup");
        let memory_anon = if memory_current > 0 {
            read_cgroup_memory_anon(Path::new(CGROUP_V2_ROOT), &control_group)
        } else {
            0
        };

        Ok(UnitState {
            name: unit.to_owned(),
            load_state: get_string(&unit_props, "LoadState"),
            active_state: get_string(&unit_props, "ActiveState"),
            sub_state: get_string(&unit_props, "SubState"),
            job_pending: job_pending(&unit_props),
            result: get_string(&service_props, "Result"),
            exec_main_code: exec_main_code_from_dbus(raw_code).to_owned(),
            exec_main_status,
            invocation_id: get_hex_bytes(&unit_props, "InvocationID"),
            start_time: usec_to_datetime(start_us),
            exit_time: usec_to_datetime(exit_us),
            memory_current,
            memory_anon,
            memory_peak: get_u64(&service_props, "MemoryPeak"),
            cpu_usage_nsec: get_u64(&service_props, "CPUUsageNSec"),
            io_read_bytes: get_u64(&service_props, "IOReadBytes"),
            io_write_bytes: get_u64(&service_props, "IOWriteBytes"),
            tasks_current: get_u64(&service_props, "TasksCurrent"),
        })
    }
}

impl SystemdClient for DbusSystemdClient {
    fn start_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>> {
        Box::pin(async move {
            tokio::time::timeout(self.start_timeout, async {
                let conn = self.connection();
                let manager = Self::manager(&conn).await?;

                // Best-effort reset of prior failed state so systemd starts cleanly.
                if let Err(err) = manager.reset_failed_unit(unit).await
                    && !is_ignorable_reset_error(&err)
                {
                    debug!(unit, error = %err, "best-effort ResetFailedUnit returned error");
                }

                // JobRemoved wakes the supervisor via subscribe(); never wait for it
                // here while the caller holds the manager lock.
                manager
                    .start_unit(unit, "replace")
                    .await
                    .map(|_| ())
                    .map_err(|e| SystemdError::Dbus(format!("StartUnit({unit}): {e}")))
            })
            .await
            .map_err(|_| SystemdError::Timeout {
                unit: unit.to_owned(),
                action: "start",
            })?
        })
    }

    fn stop_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>> {
        Box::pin(async move {
            tokio::time::timeout(self.stop_timeout, async {
                let conn = self.connection();
                let manager = Self::manager(&conn).await?;
                match manager.stop_unit(unit, "replace").await {
                    Ok(_) => Ok(()),
                    Err(err) if is_no_such_unit(&err) => Ok(()),
                    Err(err) => Err(SystemdError::Dbus(format!("StopUnit({unit}): {err}"))),
                }
            })
            .await
            .map_err(|_| SystemdError::Timeout {
                unit: unit.to_owned(),
                action: "stop",
            })?
        })
    }

    fn reset_failed_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>> {
        Box::pin(async move {
            let conn = self.connection();
            let manager = Self::manager(&conn).await?;
            match manager.reset_failed_unit(unit).await {
                Ok(()) => Ok(()),
                Err(err) if is_ignorable_reset_error(&err) => Ok(()),
                Err(err) => Err(SystemdError::Dbus(format!(
                    "ResetFailedUnit({unit}): {err}"
                ))),
            }
        })
    }

    fn get_unit_state<'a>(
        &'a self,
        unit: &'a str,
    ) -> BoxFuture<'a, Result<Option<UnitState>, SystemdError>> {
        Box::pin(async move {
            let conn = self.connection();
            let manager = Self::manager(&conn).await?;
            let path = match manager.get_unit(unit).await {
                Ok(path) => path,
                Err(err) if is_no_such_unit(&err) => return Ok(None),
                Err(err) => return Err(SystemdError::Dbus(format!("GetUnit({unit}): {err}"))),
            };
            match Self::fetch_unit_state_at_path(&conn, unit, path).await {
                Ok(state) => Ok(Some(state)),
                Err(SystemdError::Dbus(msg)) if msg.contains("UnknownObject") => Ok(None),
                Err(err) => Err(err),
            }
        })
    }

    fn list_units_by_pattern<'a>(
        &'a self,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<Vec<UnitState>, SystemdError>> {
        Box::pin(async move {
            let conn = self.connection();
            let manager = Self::manager(&conn).await?;
            let units = manager
                .list_units_by_patterns(&[], &[pattern])
                .await
                .map_err(|e| SystemdError::Dbus(format!("ListUnitsByPatterns({pattern}): {e}")))?;

            let mut out = Vec::with_capacity(units.len());
            for (name, _, _, _, _, _, path, _, _, _) in units {
                match Self::fetch_unit_state_at_path(&conn, &name, path).await {
                    Ok(state) => out.push(state),
                    Err(err) => {
                        debug!(unit = %name, error = %err, "skipping unit that disappeared during inspection");
                    }
                }
            }
            Ok(out)
        })
    }

    fn subscribe<'a>(
        &'a self,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<mpsc::Receiver<()>, SystemdError>> {
        let pattern = pattern.to_owned();
        Box::pin(async move {
            // The broker may have restarted. A new match stream on the old
            // connection is not enough: replace the transport for RPCs too.
            // Each in-flight operation keeps its own consistent connection.
            let conn = Connection::system()
                .await
                .map_err(|e| SystemdError::Dbus(e.to_string()))?;
            let manager = Self::manager(&conn).await?;

            if let Err(err) = manager.subscribe().await
                && !is_already_subscribed(&err)
            {
                return Err(SystemdError::Dbus(format!("Manager.Subscribe: {err}")));
            }

            let mut job_removed = manager
                .receive_job_removed()
                .await
                .map_err(|e| SystemdError::Dbus(e.to_string()))?;
            let mut unit_new = manager
                .receive_unit_new()
                .await
                .map_err(|e| SystemdError::Dbus(e.to_string()))?;
            let mut unit_removed = manager
                .receive_unit_removed()
                .await
                .map_err(|e| SystemdError::Dbus(e.to_string()))?;
            let mut reloading = manager
                .receive_reloading()
                .await
                .map_err(|e| SystemdError::Dbus(e.to_string()))?;

            *self.conn.write().expect("D-Bus connection lock poisoned") = conn.clone();
            let (tx, rx) = mpsc::channel(32);

            tokio::spawn(async move {
                // Keep `manager` and `conn` alive inside the signal task.
                let _keep_conn = conn;
                let _keep_manager = manager;

                loop {
                    tokio::select! {
                        _ = tx.closed() => break,
                        sig = job_removed.next() => {
                            let Some(sig) = sig else { break; };
                            if let Ok(args) = sig.args()
                                && matches_unit_pattern(&pattern, &args.unit)
                            {
                                let _ = tx.try_send(());
                            }
                        }
                        sig = unit_new.next() => {
                            let Some(sig) = sig else { break; };
                            if let Ok(args) = sig.args()
                                && matches_unit_pattern(&pattern, &args.id)
                            {
                                let _ = tx.try_send(());
                            }
                        }
                        sig = unit_removed.next() => {
                            let Some(sig) = sig else { break; };
                            if let Ok(args) = sig.args()
                                && matches_unit_pattern(&pattern, &args.id)
                            {
                                let _ = tx.try_send(());
                            }
                        }
                        sig = reloading.next() => {
                            let Some(sig) = sig else { break; };
                            if let Ok(args) = sig.args()
                                && !args.active
                            {
                                debug!("systemd daemon-reload finished; triggering reconcile");
                                let _ = tx.try_send(());
                            }
                        }
                    }
                }
                debug!("systemd D-Bus signal subscriber task exited");
            });

            Ok(rx)
        })
    }
}

fn is_already_subscribed(err: &zbus::Error) -> bool {
    let text = err.to_string();
    text.contains("AlreadySubscribed")
}

fn is_no_such_unit(err: &zbus::Error) -> bool {
    let msg = err.to_string();
    msg.contains("org.freedesktop.systemd1.NoSuchUnit") || msg.contains("NoSuchUnit")
}

fn is_ignorable_reset_error(err: &zbus::Error) -> bool {
    let msg = err.to_string();
    is_no_such_unit(err)
        || msg.contains("org.freedesktop.systemd1.UnitNotLoaded")
        || msg.contains("NotFailed")
        || msg.contains("not failed")
}

fn job_pending(map: &HashMap<String, OwnedValue>) -> bool {
    // Unit.Job is (uo): ID zero means no job, regardless of the object path.
    let Some(Value::Structure(job)) = map.get("Job").map(|v| &**v) else {
        return false;
    };
    matches!(job.fields(), [Value::U32(id), Value::ObjectPath(_)] if *id != 0)
}

fn get_string(map: &HashMap<String, OwnedValue>, key: &str) -> String {
    map.get(key)
        .and_then(|v| <&str>::try_from(v).ok())
        .map(ToOwned::to_owned)
        .unwrap_or_default()
}

fn get_u64(map: &HashMap<String, OwnedValue>, key: &str) -> u64 {
    let val = map
        .get(key)
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0);
    if val == u64::MAX { 0 } else { val }
}

fn get_i32(map: &HashMap<String, OwnedValue>, key: &str) -> i32 {
    map.get(key)
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(0)
}

fn get_hex_bytes(map: &HashMap<String, OwnedValue>, key: &str) -> String {
    let Some(val) = map.get(key) else {
        return String::new();
    };
    let Value::Array(arr) = &**val else {
        return String::new();
    };
    let mut hex = String::with_capacity(arr.len() * 2);
    for elem in arr.iter() {
        let Ok(byte) = u8::try_from(elem) else {
            return String::new();
        };
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn usec_to_datetime(usec: u64) -> Option<DateTime<Utc>> {
    if usec == 0 || usec == u64::MAX {
        return None;
    }
    let secs = i64::try_from(usec / 1_000_000).ok()?;
    let nanos = u32::try_from((usec % 1_000_000) * 1_000).ok()?;
    DateTime::from_timestamp(secs, nanos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;
    use zbus::connection::Builder;
    use zbus::zvariant::ObjectPath;

    const JOB_PATH: &str = "/org/freedesktop/systemd1/job/42";

    #[test]
    fn pending_job_uses_unit_job_id() {
        let mut props = HashMap::new();
        assert!(!job_pending(&props));
        for id in [0u32, 42] {
            let path = ObjectPath::from_static_str(JOB_PATH).unwrap();
            let job = OwnedValue::try_from(Value::from((id, path))).unwrap();
            props.insert("Job".to_owned(), job);
            assert_eq!(job_pending(&props), id != 0);
        }
    }

    // A private socket pair exercises the real proxy without a bus or systemd.
    const GUID: &str = "0123456789abcdef0123456789abcdef";
    const UNIT: &str = "example.service";

    async fn client_pair() -> (DbusSystemdClient, UnixStream) {
        let (socket, peer) = UnixStream::pair().unwrap();
        let conn = Builder::authenticated_socket(socket, GUID)
            .unwrap()
            .build()
            .await
            .unwrap();
        let client = DbusSystemdClient {
            conn: Arc::new(RwLock::new(conn)),
            start_timeout: DEFAULT_ENQUEUE_TIMEOUT,
            stop_timeout: DEFAULT_ENQUEUE_TIMEOUT,
        };
        (client, peer)
    }

    #[tokio::test]
    async fn start_and_stop_accept_job_paths_without_job_removed() {
        let (client, peer) = client_pair().await;
        let server = Builder::authenticated_socket(peer, GUID)
            .unwrap()
            .build()
            .await
            .unwrap();
        let mut calls = zbus::MessageStream::from(&server);
        let serve = async {
            let path = ObjectPath::from_static_str(JOB_PATH).unwrap();
            while let Some(call) = calls.next().await {
                let call = call.unwrap();
                let header = call.header();
                let method = header.member().unwrap().as_str();
                if method == "ResetFailedUnit" {
                    server.reply(&header, &()).await.unwrap();
                    continue;
                }
                assert!(matches!(method, "StartUnit" | "StopUnit"));
                let body = call.body();
                let (unit, mode): (&str, &str) = body.deserialize().unwrap();
                assert_eq!(mode, "replace");
                if unit == UNIT {
                    server.reply(&header, &path).await.unwrap();
                } else {
                    let error = match unit {
                        "missing.service" => "org.freedesktop.systemd1.NoSuchUnit",
                        "denied.service" => "org.freedesktop.DBus.Error.AccessDenied",
                        _ => panic!("unexpected unit: {unit}"),
                    };
                    server.reply_error(&header, error, &unit).await.unwrap();
                }
            }
        };
        let exercise = async {
            client.start_unit(UNIT).await.unwrap();
            client.stop_unit(UNIT).await.unwrap();
            client.stop_unit("missing.service").await.unwrap();
            assert!(matches!(client.start_unit("missing.service").await,
                Err(SystemdError::Dbus(err)) if err.contains("StartUnit") && err.contains("NoSuchUnit")));
            assert!(matches!(client.stop_unit("denied.service").await,
                Err(SystemdError::Dbus(err)) if err.contains("StopUnit") && err.contains("AccessDenied")));
        };
        tokio::select! {
            () = serve => panic!("unexpected end of D-Bus requests"),
            () = exercise => (),
        }
    }

    #[tokio::test]
    async fn enqueue_timeouts_cover_unanswered_rpcs_including_reset() {
        let (client, _silent_peer) = client_pair().await;
        let client = client.with_timeouts(Duration::from_millis(10), Duration::from_millis(10));
        tokio::time::timeout(Duration::from_secs(1), async {
            assert!(matches!(
                client.start_unit(UNIT).await,
                Err(SystemdError::Timeout {
                    action: "start",
                    ..
                })
            ));
            assert!(matches!(
                client.stop_unit(UNIT).await,
                Err(SystemdError::Timeout { action: "stop", .. })
            ));
        })
        .await
        .unwrap();
    }
}

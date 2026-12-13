use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use tokio::sync::mpsc;

use super::{BoxFuture, SystemdClient, SystemdError, UnitState, matches_unit_pattern};

type ListHook = Box<dyn FnMut(&mut FakeState) + Send>;
type StartHook = Box<dyn FnMut(&str, &mut FakeState) -> Result<(), SystemdError> + Send>;

#[derive(Default)]
pub struct FakeState {
    pub units: BTreeMap<String, UnitState>,
    pub started_units: Vec<String>,
    pub stopped_units: Vec<String>,
    pub reset_failed_units: Vec<String>,
    pub next_invocation_seq: u64,
    pub start_hooks: VecDeque<StartHook>,
    pub list_hooks: VecDeque<ListHook>,
    pub subscribers: Vec<mpsc::Sender<()>>,
}

impl FakeState {
    pub fn alloc_invocation_id(&mut self) -> String {
        self.next_invocation_seq += 1;
        format!("{:032x}", self.next_invocation_seq)
    }

    pub fn notify_all(&mut self) {
        self.subscribers.retain(|tx| !tx.is_closed());
        for tx in &self.subscribers {
            let _ = tx.try_send(());
        }
    }
}

/// Thread-safe in-memory [`SystemdClient`] for deterministic unit and integration tests.
#[derive(Clone, Default)]
pub struct FakeSystemdClient {
    state: Arc<Mutex<FakeState>>,
}

impl FakeSystemdClient {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
        let mut guard = self.state.lock().expect("fake systemd mutex poisoned");
        f(&mut guard)
    }

    /// Inserts or replaces a running unit (e.g. simulating an existing job before restart
    /// or an external `systemctl start`).
    pub fn insert_running_unit(&self, unit: &str, invocation_id: Option<&str>) -> String {
        self.with_state(|st| {
            let inv = invocation_id
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| st.alloc_invocation_id());
            let now = Utc::now();
            st.units.insert(
                unit.to_owned(),
                UnitState {
                    name: unit.to_owned(),
                    load_state: "loaded".to_owned(),
                    active_state: "active".to_owned(),
                    sub_state: "running".to_owned(),
                    result: "success".to_owned(),
                    exec_main_code: String::new(),
                    exec_main_status: 0,
                    invocation_id: inv.clone(),
                    job_pending: false,
                    start_time: Some(now),
                    exit_time: None,
                    memory_current: 16 * 1024 * 1024,
                    memory_anon: 4 * 1024 * 1024,
                    memory_peak: 24 * 1024 * 1024,
                    cpu_usage_nsec: 250_000_000,
                    io_read_bytes: 1024,
                    io_write_bytes: 2048,
                    tasks_current: 2,
                },
            );
            st.notify_all();
            inv
        })
    }

    /// Transitions a unit to a terminal state (or unloads it immediately if `keep_loaded == false`).
    pub fn finish_unit(
        &self,
        unit: &str,
        service_result: &str,
        exit_code: &str,
        exit_status: i32,
        keep_loaded: bool,
    ) -> Option<UnitState> {
        self.with_state(|st| {
            let now = Utc::now();
            let finished = {
                let existing = st.units.get_mut(unit)?;
                existing.active_state = if service_result == "success" {
                    "inactive".to_owned()
                } else {
                    "failed".to_owned()
                };
                existing.sub_state = if service_result == "success" {
                    "dead".to_owned()
                } else {
                    "failed".to_owned()
                };
                existing.result = service_result.to_owned();
                existing.exec_main_code = exit_code.to_owned();
                existing.exec_main_status = exit_status;
                existing.exit_time = Some(now);
                existing.clone()
            };
            if !keep_loaded {
                st.units.remove(unit);
            }
            st.notify_all();
            Some(finished)
        })
    }

    /// Removes a unit from systemd memory (simulating automatic unload after exit).
    pub fn unload_unit(&self, unit: &str) {
        self.with_state(|st| {
            st.units.remove(unit);
            st.notify_all();
        });
    }

    /// Updates cgroup accounting counters on an active unit.
    #[allow(clippy::too_many_arguments)]
    pub fn set_unit_stats(
        &self,
        unit: &str,
        memory_current: u64,
        memory_peak: u64,
        cpu_usage_nsec: u64,
        io_read_bytes: u64,
        io_write_bytes: u64,
        tasks_current: u64,
    ) {
        self.with_state(|st| {
            if let Some(u) = st.units.get_mut(unit) {
                u.memory_current = memory_current;
                u.memory_anon = u.memory_anon.min(memory_current);
                u.memory_peak = memory_peak;
                u.cpu_usage_nsec = cpu_usage_nsec;
                u.io_read_bytes = io_read_bytes;
                u.io_write_bytes = io_write_bytes;
                u.tasks_current = tasks_current;
            }
        });
    }

    /// Updates anonymous RSS cgroup accounting counter on an active unit.
    pub fn set_unit_memory_anon(&self, unit: &str, memory_anon: u64) {
        self.with_state(|st| {
            if let Some(u) = st.units.get_mut(unit) {
                u.memory_anon = memory_anon;
            }
        });
    }

    /// Registers a one-shot hook executed on the next `start_unit` call.
    pub fn push_start_hook(
        &self,
        hook: impl FnMut(&str, &mut FakeState) -> Result<(), SystemdError> + Send + 'static,
    ) {
        self.with_state(|st| st.start_hooks.push_back(Box::new(hook)));
    }

    /// Registers a one-shot hook executed right at the start of the next `list_units_by_pattern`.
    pub fn push_list_hook(&self, hook: impl FnMut(&mut FakeState) + Send + 'static) {
        self.with_state(|st| st.list_hooks.push_back(Box::new(hook)));
    }

    pub fn started_units(&self) -> Vec<String> {
        self.with_state(|st| st.started_units.clone())
    }

    pub fn stopped_units(&self) -> Vec<String> {
        self.with_state(|st| st.stopped_units.clone())
    }

    pub fn unit_invocation_id(&self, unit: &str) -> Option<String> {
        self.with_state(|st| st.units.get(unit).map(|u| u.invocation_id.clone()))
    }
}

impl SystemdClient for FakeSystemdClient {
    fn start_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>> {
        Box::pin(async move {
            self.with_state(|st| {
                st.started_units.push(unit.to_owned());
                if let Some(mut hook) = st.start_hooks.pop_front() {
                    return hook(unit, st);
                }
                let inv = st.alloc_invocation_id();
                let now = Utc::now();
                st.units.insert(
                    unit.to_owned(),
                    UnitState {
                        name: unit.to_owned(),
                        load_state: "loaded".to_owned(),
                        active_state: "active".to_owned(),
                        sub_state: "running".to_owned(),
                        result: "success".to_owned(),
                        exec_main_code: String::new(),
                        exec_main_status: 0,
                        invocation_id: inv,
                        job_pending: false,
                        start_time: Some(now),
                        exit_time: None,
                        memory_current: 8 * 1024 * 1024,
                        memory_anon: 2 * 1024 * 1024,
                        memory_peak: 8 * 1024 * 1024,
                        cpu_usage_nsec: 100_000_000,
                        io_read_bytes: 0,
                        io_write_bytes: 0,
                        tasks_current: 1,
                    },
                );
                st.notify_all();
                Ok(())
            })
        })
    }

    fn stop_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>> {
        Box::pin(async move {
            self.with_state(|st| {
                st.stopped_units.push(unit.to_owned());
                if let Some(u) = st.units.get_mut(unit) {
                    u.active_state = "inactive".to_owned();
                    u.sub_state = "dead".to_owned();
                    u.result = "success".to_owned();
                    u.exec_main_code = "killed".to_owned();
                    u.exec_main_status = 15;
                    u.exit_time = Some(Utc::now());
                }
                st.notify_all();
                Ok(())
            })
        })
    }

    fn reset_failed_unit<'a>(&'a self, unit: &'a str) -> BoxFuture<'a, Result<(), SystemdError>> {
        Box::pin(async move {
            self.with_state(|st| {
                st.reset_failed_units.push(unit.to_owned());
                if let Some(u) = st.units.get(unit)
                    && u.active_state == "failed"
                {
                    st.units.remove(unit);
                }
            });
            Ok(())
        })
    }

    fn get_unit_state<'a>(
        &'a self,
        unit: &'a str,
    ) -> BoxFuture<'a, Result<Option<UnitState>, SystemdError>> {
        Box::pin(async move { Ok(self.with_state(|st| st.units.get(unit).cloned())) })
    }

    fn list_units_by_pattern<'a>(
        &'a self,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<Vec<UnitState>, SystemdError>> {
        Box::pin(async move {
            Ok(self.with_state(|st| {
                if let Some(mut hook) = st.list_hooks.pop_front() {
                    hook(st);
                }
                st.units
                    .values()
                    .filter(|u| matches_unit_pattern(pattern, &u.name))
                    .cloned()
                    .collect()
            }))
        })
    }

    fn subscribe<'a>(
        &'a self,
        _pattern: &'a str,
    ) -> BoxFuture<'a, Result<mpsc::Receiver<()>, SystemdError>> {
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(32);
            self.with_state(|st| st.subscribers.push(tx));
            Ok(rx)
        })
    }
}

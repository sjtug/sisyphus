use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use sisyphus_schema::config::ResolvedRepo;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use crate::executil::prepare_command;
use crate::systemd::Outcome;

const MAX_CAPTURED_LINES: usize = 20;

/// Completion event emitted by [`LocalRunner`] when a child process exits or is stopped.
#[derive(Debug, Clone)]
pub struct LocalCompletion {
    pub worker: String,
    pub invocation_id: String,
    pub outcome: Outcome,
    pub exit_status: i32,
    pub start_time: DateTime<Utc>,
    pub finish_time: DateTime<Utc>,
    pub duration_ns: u64,
    pub stdout: Vec<String>,
    pub stderr: Vec<String>,
}

/// Isolated child-process runner used exclusively when `executor.backend = "local"`.
#[derive(Clone)]
pub struct LocalRunner {
    stop_channels: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
    completion_tx: mpsc::UnboundedSender<LocalCompletion>,
    wake_tx: mpsc::Sender<()>,
    seq: Arc<std::sync::atomic::AtomicU64>,
}

impl LocalRunner {
    pub fn new(
        completion_tx: mpsc::UnboundedSender<LocalCompletion>,
        wake_tx: mpsc::Sender<()>,
    ) -> Self {
        Self {
            stop_channels: Arc::new(Mutex::new(HashMap::new())),
            completion_tx,
            wake_tx,
            seq: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        }
    }

    /// Spawns a local sync process for `repo`, returning its synthetic invocation ID.
    pub fn spawn(&self, repo: ResolvedRepo) -> Result<String, String> {
        let prepared = prepare_command(&repo, std::env::vars_os()).map_err(|e| e.to_string())?;
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let invocation_id = format!("local-{seq:026x}");
        let worker = repo.name.clone();
        let start_time = Utc::now();

        let mut cmd = Command::new(&prepared.program);
        cmd.args(&prepared.args)
            .env_clear()
            .envs(&prepared.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        if let Some(limit_bytes) = prepared.rlimit_mem_bytes {
            // SAFETY: `apply_rlimit_as` only calls POSIX `getrlimit`/`setrlimit`.
            unsafe {
                cmd.pre_exec(move || {
                    crate::executil::apply_rlimit_as(limit_bytes)
                        .map_err(|err| std::io::Error::other(err.to_string()))
                });
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn {:?}: {err}", prepared.program))?;

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
        {
            let mut map = self
                .stop_channels
                .lock()
                .expect("local runner mutex poisoned");
            map.insert(worker.clone(), stop_tx);
        }

        let stop_channels = self.stop_channels.clone();
        let completion_tx = self.completion_tx.clone();
        let wake_tx = self.wake_tx.clone();
        let inv_for_task = invocation_id.clone();

        tokio::spawn(async move {
            let stdout_task = tokio::spawn(async move { capture_tail(stdout_pipe).await });
            let stderr_task = tokio::spawn(async move { capture_tail(stderr_pipe).await });

            let mut canceled = false;
            let status_res = tokio::select! {
                res = child.wait() => res,
                _ = &mut stop_rx => {
                    canceled = true;
                    debug!(worker = %worker, "stopping local worker process");
                    if let Err(err) = child.kill().await {
                        warn!(worker = %worker, error = %err, "failed to kill local worker");
                    }
                    child.wait().await
                }
            };

            {
                let mut map = stop_channels.lock().expect("local runner mutex poisoned");
                map.remove(&worker);
            }

            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            let finish_time = Utc::now();
            let duration_ns = (finish_time - start_time)
                .num_nanoseconds()
                .and_then(|ns| u64::try_from(ns).ok())
                .unwrap_or(0);

            let (exit_status, outcome) = match status_res {
                Ok(status) => {
                    let code = status.code().unwrap_or(if canceled { 143 } else { -1 });
                    let outcome = if canceled {
                        Outcome::Canceled
                    } else if status.success() {
                        Outcome::Success
                    } else if code == 124 {
                        Outcome::Timeout
                    } else {
                        Outcome::Fail
                    };
                    (code, outcome)
                }
                Err(err) => {
                    warn!(worker = %worker, error = %err, "failed waiting on local worker");
                    (
                        -1,
                        if canceled {
                            Outcome::Canceled
                        } else {
                            Outcome::Fail
                        },
                    )
                }
            };

            let _ = completion_tx.send(LocalCompletion {
                worker,
                invocation_id: inv_for_task,
                outcome,
                exit_status,
                start_time,
                finish_time,
                duration_ns,
                stdout,
                stderr,
            });
            let _ = wake_tx.try_send(());
        });

        Ok(invocation_id)
    }

    /// Signals an active local worker to terminate, returning `true` if a live handle existed.
    pub fn stop(&self, worker: &str) -> bool {
        let tx = {
            let mut map = self
                .stop_channels
                .lock()
                .expect("local runner mutex poisoned");
            map.remove(worker)
        };
        if let Some(tx) = tx {
            let _ = tx.send(());
            true
        } else {
            false
        }
    }

    /// Terminates all active local workers (used on local-mode shutdown).
    pub fn stop_all(&self) {
        let channels: Vec<_> = {
            let mut map = self
                .stop_channels
                .lock()
                .expect("local runner mutex poisoned");
            map.drain().collect()
        };
        for (_, tx) in channels {
            let _ = tx.send(());
        }
    }

    pub fn is_active(&self, worker: &str) -> bool {
        let map = self
            .stop_channels
            .lock()
            .expect("local runner mutex poisoned");
        map.contains_key(worker)
    }
}

async fn capture_tail<R>(pipe: Option<R>) -> Vec<String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let Some(pipe) = pipe else {
        return Vec::new();
    };
    let mut reader = BufReader::new(pipe).lines();
    let mut ring: VecDeque<String> = VecDeque::with_capacity(MAX_CAPTURED_LINES);
    while let Ok(Some(line)) = reader.next_line().await {
        if ring.len() == MAX_CAPTURED_LINES {
            ring.pop_front();
        }
        ring.push_back(line);
    }
    ring.into_iter().collect()
}

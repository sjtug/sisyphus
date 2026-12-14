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
    pub fn spawn(&self, repo: ResolvedRepo) -> Result<(String, DateTime<Utc>), String> {
        let prepared = prepare_command(&repo, std::env::vars_os()).map_err(|e| e.to_string())?;
        let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let invocation_id = format!("local-{seq:026x}");
        let worker = repo.name.clone();

        let mut cmd = Command::new(&prepared.program);
        cmd.args(&prepared.args)
            .env_clear()
            .envs(&prepared.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        cmd.process_group(0);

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
        let start_time = Utc::now();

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
                biased;
                res = child.wait() => res,
                _ = &mut stop_rx => {
                    canceled = true;
                    debug!(worker = %worker, "stopping local process group");
                    terminate(&mut child).await
                }
            };

            {
                let mut map = stop_channels.lock().expect("local runner mutex poisoned");
                map.remove(&worker);
            }

            let finish_time = Utc::now();
            let (stdout, stderr) = tokio::join!(finish_tail(stdout_task), finish_tail(stderr_task));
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

        Ok((invocation_id, start_time))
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

/// Keep the leader unreaped through the grace period: descendants may
/// ignore SIGTERM, and the group ID cannot be reused before we signal it.
#[cfg(unix)]
async fn terminate(child: &mut tokio::process::Child) -> std::io::Result<std::process::ExitStatus> {
    if let Some(pid) = child.id() {
        let signal = |sig| {
            // SAFETY: the child is the leader of its own process group.
            if unsafe { libc::killpg(pid as libc::pid_t, sig) } != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    warn!(pid, error = %err, "failed to signal process group");
                }
            }
        };
        signal(libc::SIGTERM);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        signal(libc::SIGKILL);
    }
    child.wait().await
}

#[cfg(not(unix))]
async fn terminate(child: &mut tokio::process::Child) -> std::io::Result<std::process::ExitStatus> {
    child.start_kill()?;
    child.wait().await
}

// A detached process inheriting a pipe must not hold a slot forever.
async fn finish_tail(mut task: tokio::task::JoinHandle<Vec<String>>) -> Vec<String> {
    match tokio::time::timeout(std::time::Duration::from_secs(1), &mut task).await {
        Ok(lines) => lines.unwrap_or_default(),
        Err(_) => {
            task.abort();
            Vec::new()
        }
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[tokio::test]
    async fn termination_reaps_leader_and_kills_stubborn_descendant() {
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; sleep 60 & echo ready; wait"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some("ready"));
        let status = terminate(&mut child).await.unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(child.id().is_none());
        // The descendant inherited stdout; EOF means it was stopped too.
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    }
}

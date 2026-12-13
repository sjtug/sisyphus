use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use clap::{ArgAction, Args, Subcommand};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::{Method, Request, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use sisyphus_schema::config::{
    CliOverrides, Config, DEFAULT_SYSTEMD_UNIT_TEMPLATE, parse_time_span,
};

use crate::manager::{ManagerDetail, ReloadSummary, WorkerDetail};
use crate::systemd::{Outcome, unit_name};

const DEFAULT_UNIX_SOCKET: &str = "/run/sisyphus/sisyphus.sock";
const DEFAULT_UNIT_CONFIG: &str = "/etc/sisyphus/runtime.kdl";
const DEFAULT_CTL_TIMEOUT: &str = "15s";

#[derive(Debug, Args)]
pub struct CtlArgs {
    /// Path to the admin Unix domain socket.
    #[arg(long = "socket", default_value = DEFAULT_UNIX_SOCKET, value_name = "PATH")]
    pub socket: PathBuf,

    /// Optional HTTP base URL (e.g. `http://127.0.0.1:7001`) instead of Unix socket.
    #[arg(long = "url", value_name = "URL")]
    pub url: Option<String>,

    /// Total connect + request/response timeout (e.g. `15s`, `1min`).
    #[arg(long = "timeout", default_value = DEFAULT_CTL_TIMEOUT, value_name = "DURATION")]
    pub timeout: String,

    #[command(subcommand)]
    pub command: CtlCommand,
}

#[derive(Debug, Subcommand)]
pub enum CtlCommand {
    /// Show manager overview or a specific worker's status.
    Status {
        /// Optional worker name to inspect.
        worker: Option<String>,
        /// Output raw JSON.
        #[arg(long = "json")]
        json: bool,
    },
    /// Trigger an immediate sync for a worker.
    Start {
        worker: String,
        /// Bypass `concurrent_limit` and launch immediately.
        #[arg(long = "force")]
        force: bool,
    },
    /// Stop an active, queued, or retrying worker.
    Stop { worker: String },
    /// Stop (if running) and re-trigger a worker.
    Restart {
        worker: String,
        /// Bypass `concurrent_limit` and launch immediately.
        #[arg(long = "force")]
        force: bool,
    },
    /// Reload configuration from disk (preserving daemon CLI overrides).
    Reload,
    /// Pause scheduling of new sync jobs (running jobs keep running).
    Pause,
    /// Resume scheduling of sync jobs.
    Resume,
    /// Print the systemd service unit name for a repository (offline, no daemon required).
    Unit {
        worker: String,
        /// Optional KDL config file(s) to read `executor.unit-template` from (defaults to `/etc/sisyphus/runtime.kdl` if present).
        #[arg(
            short = 'c',
            long = "config",
            visible_alias = "conf",
            value_name = "FILE",
            action = ArgAction::Append
        )]
        config: Vec<PathBuf>,
    },
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn parse_base_url(base_url: &str) -> Result<(String, String), String> {
    let uri: Uri = base_url
        .parse()
        .map_err(|err| format!("invalid --url {base_url:?}: {err}"))?;
    match uri.scheme_str() {
        Some("http") => {}
        Some(other) => {
            return Err(format!(
                "unsupported scheme {other:?} in --url {base_url:?} (only http:// is supported)"
            ));
        }
        None => {
            return Err(format!("--url must include http:// scheme (got {base_url:?})"));
        }
    }
    let authority = uri
        .authority()
        .ok_or_else(|| format!("--url is missing host/authority (got {base_url:?})"))?;
    if let Some(pq) = uri.path_and_query()
        && pq.as_str() != "/"
        && !pq.as_str().is_empty()
    {
        return Err(format!(
            "--url must be a base origin without path or query (got {base_url:?})"
        ));
    }
    let host = authority.host();
    let port = authority.port_u16().unwrap_or(80);
    let dial_addr = if host.starts_with('[') || !host.contains(':') {
        format!("{host}:{port}")
    } else {
        format!("[{host}]:{port}")
    };
    Ok((dial_addr, authority.as_str().to_owned()))
}

async fn send_request(
    socket: &Path,
    url: Option<&str>,
    method: Method,
    path_and_query: &str,
    timeout: Duration,
) -> Result<(StatusCode, String), String> {
    tokio::time::timeout(timeout, send_request_inner(socket, url, method, path_and_query))
        .await
        .map_err(|_| {
            format!(
                "request to daemon timed out after {}s",
                timeout.as_secs_f64()
            )
        })?
}

async fn send_request_inner(
    socket: &Path,
    url: Option<&str>,
    method: Method,
    path_and_query: &str,
) -> Result<(StatusCode, String), String> {
    if let Some(base_url) = url {
        let (dial_addr, host_header) = parse_base_url(base_url)?;
        let stream = tokio::net::TcpStream::connect(&dial_addr)
            .await
            .map_err(|err| format!("failed to connect to {dial_addr}: {err}"))?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io)
            .await
            .map_err(|err| format!("HTTP handshake failed: {err}"))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header("host", host_header)
            .body(Empty::<Bytes>::new())
            .map_err(|err| format!("failed to build request: {err}"))?;

        let resp = sender
            .send_request(req)
            .await
            .map_err(|err| format!("HTTP request failed: {err}"))?;
        let status = resp.status();
        let body_bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| format!("failed to read HTTP response body: {err}"))?
            .to_bytes();
        let body = String::from_utf8_lossy(&body_bytes).into_owned();
        return Ok((status, body));
    }

    #[cfg(unix)]
    {
        let stream = tokio::net::UnixStream::connect(socket)
            .await
            .map_err(|err| {
                if err.kind() == io::ErrorKind::PermissionDenied {
                    format!(
                        "failed to connect to Unix socket {}: {err} (hint: socket is root-only 0600; try running with sudo)",
                        socket.display()
                    )
                } else {
                    format!(
                        "failed to connect to Unix socket {}: {err}",
                        socket.display()
                    )
                }
            })?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io)
            .await
            .map_err(|err| format!("HTTP handshake over Unix socket failed: {err}"))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header("host", "localhost")
            .body(Empty::<Bytes>::new())
            .map_err(|err| format!("failed to build request: {err}"))?;

        let resp = sender
            .send_request(req)
            .await
            .map_err(|err| format!("HTTP request over Unix socket failed: {err}"))?;
        let status = resp.status();
        let body_bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|err| format!("failed to read response body: {err}"))?
            .to_bytes();
        let body = String::from_utf8_lossy(&body_bytes).into_owned();
        Ok((status, body))
    }

    #[cfg(not(unix))]
    {
        let _ = (socket, method, path_and_query);
        Err("Unix domain sockets are only supported on Unix platforms; pass --url".to_owned())
    }
}

fn ensure_success(status: StatusCode, body: String) -> Result<String, String> {
    if status.is_success() {
        Ok(body)
    } else {
        Err(format!(
            "daemon returned HTTP {}: {}",
            status.as_u16(),
            body.trim()
        ))
    }
}

fn format_last_outcome(w: &WorkerDetail) -> &'static str {
    match w.last_outcome {
        Some(Outcome::Success) => "ok",
        Some(Outcome::Timeout) => "timeout",
        Some(Outcome::Fail) => "fail",
        Some(Outcome::Canceled) => "canceled",
        Some(Outcome::Unknown) => "unknown",
        None => {
            if w.result {
                "ok"
            } else {
                "fail"
            }
        }
    }
}

fn format_elapsed(start: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(start) = start else {
        return "-".to_owned();
    };
    let secs = (now - start).num_seconds().max(0);
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    let rem = secs % 60;
    if hours > 0 {
        format!("{hours}h{mins:02}m")
    } else if mins > 0 {
        format!("{mins}m{rem:02}s")
    } else {
        format!("{rem}s")
    }
}

fn print_worker_table(detail: &ManagerDetail) {
    let now = Utc::now();
    println!(
        "Manager: running={} backend={:?} active={}/{} queued={} retrying={} total={}",
        detail.running,
        detail.backend,
        detail.active_workers,
        detail.concurrent_limit,
        detail.queued_workers,
        detail.retrying_workers,
        detail.total_workers
    );
    println!(
        "{:<36} {:<10} {:<9} {:<6} {:<6} {:<9} UNIT",
        "WORKER", "STATE", "LAST", "FAILS", "EXIT", "ELAPSED"
    );
    for w in detail.workers.values() {
        let exit_str = w
            .last_exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_owned());
        let elapsed_str = if w.running || w.stopping {
            format_elapsed(w.current_start_time, now)
        } else {
            "-".to_owned()
        };
        let unit = w.unit_name.as_deref().unwrap_or("-");
        println!(
            "{:<36} {:<10} {:<9} {:<6} {:<6} {:<9} {}",
            w.name,
            w.state,
            format_last_outcome(w),
            w.consecutive_failures,
            exit_str,
            elapsed_str,
            unit
        );
    }
}

fn print_single_worker(w: &WorkerDetail) {
    println!("Worker: {}", w.name);
    println!("State: {}", w.state);
    if let Some(u) = &w.unit_name {
        println!("Unit: {u}");
    }
    println!(
        "LastResult: {} (last_outcome={:?}, last_exit_code={:?}, consecutive_failures={})",
        format_last_outcome(w),
        w.last_outcome,
        w.last_exit_code,
        w.consecutive_failures
    );
    if !w.interval.is_empty() {
        println!("Interval: {}", w.interval);
    }
    if let Some(inv) = &w.invocation_id {
        println!("InvocationID: {inv}");
    }
    if let Some(started) = w.current_start_time {
        println!(
            "CurrentStartTime: {started} (elapsed={})",
            format_elapsed(Some(started), Utc::now())
        );
    }
    if let Some(fin) = w.last_finished {
        println!("LastSuccess: {fin}");
    }
    if let Some(att_fin) = w.last_attempt_finished {
        println!("LastAttemptFinished: {att_fin}");
    }
    if !w.running
        && !w.stopping
        && let Some(next_run) = w.next_run_at
    {
        println!("NextRunAt: {next_run}");
    }
    if let Some(next) = w.next_retry_at {
        println!(
            "NextRetryAt: {next} (attempt {}/{})",
            w.current_attempt, w.retry_limit
        );
    }
}

pub async fn run(args: CtlArgs) -> Result<(), String> {
    let timeout_span = parse_time_span(&args.timeout)
        .map_err(|err| format!("invalid --timeout {:?}: {err}", args.timeout))?;
    if timeout_span.is_zero() {
        return Err("--timeout must be > 0".to_owned());
    }
    let timeout = timeout_span.as_duration();
    let url = args.url.as_deref();
    match args.command {
        CtlCommand::Unit { worker, config } => {
            let template = if !config.is_empty() {
                let cfg = Config::load_files(&config, &CliOverrides::default())
                    .map_err(|err| format!("failed to load config: {err}"))?;
                cfg.executor.systemd.unit_template
            } else {
                let default_path = Path::new(DEFAULT_UNIT_CONFIG);
                if default_path.exists() {
                    let cfg = Config::load_file(default_path, &CliOverrides::default())
                        .map_err(|err| {
                            format!(
                                "failed to load config {}: {err}",
                                default_path.display()
                            )
                        })?;
                    cfg.executor.systemd.unit_template
                } else {
                    DEFAULT_SYSTEMD_UNIT_TEMPLATE.to_owned()
                }
            };
            let unit = unit_name(&template, &worker).map_err(|e| e.to_string())?;
            println!("{unit}");
            Ok(())
        }
        CtlCommand::Status { worker: None, json } => {
            let (status, body) = send_request(
                &args.socket,
                url,
                Method::GET,
                "/sisyphus/v1/admin/manager/detail",
                timeout,
            )
            .await?;
            let body = ensure_success(status, body)?;
            if json {
                println!("{body}");
            } else {
                let detail: ManagerDetail =
                    serde_json::from_str(&body).map_err(|e| format!("invalid JSON: {e}"))?;
                print_worker_table(&detail);
            }
            Ok(())
        }
        CtlCommand::Status {
            worker: Some(name),
            json,
        } => {
            let path = format!(
                "/sisyphus/v1/admin/worker?name={}",
                percent_encode_query(&name)
            );
            let (status, body) =
                send_request(&args.socket, url, Method::GET, &path, timeout).await?;
            let body = ensure_success(status, body)?;
            if json {
                println!("{body}");
            } else {
                let detail: WorkerDetail =
                    serde_json::from_str(&body).map_err(|e| format!("invalid JSON: {e}"))?;
                print_single_worker(&detail);
            }
            Ok(())
        }
        CtlCommand::Start { worker, force } => {
            let path = format!(
                "/sisyphus/v1/admin/worker/start?name={}&force={}",
                percent_encode_query(&worker),
                force
            );
            let (status, body) =
                send_request(&args.socket, url, Method::POST, &path, timeout).await?;
            let body = ensure_success(status, body)?;
            let detail: WorkerDetail =
                serde_json::from_str(&body).map_err(|e| format!("invalid JSON: {e}"))?;
            println!("started {} (state={})", detail.name, detail.state);
            Ok(())
        }
        CtlCommand::Stop { worker } => {
            let path = format!(
                "/sisyphus/v1/admin/worker/stop?name={}",
                percent_encode_query(&worker)
            );
            let (status, body) =
                send_request(&args.socket, url, Method::POST, &path, timeout).await?;
            let body = ensure_success(status, body)?;
            let detail: WorkerDetail =
                serde_json::from_str(&body).map_err(|e| format!("invalid JSON: {e}"))?;
            println!("stopped {} (state={})", detail.name, detail.state);
            Ok(())
        }
        CtlCommand::Restart { worker, force } => {
            let path = format!(
                "/sisyphus/v1/admin/worker/restart?name={}&force={}",
                percent_encode_query(&worker),
                force
            );
            let (status, body) =
                send_request(&args.socket, url, Method::POST, &path, timeout).await?;
            let body = ensure_success(status, body)?;
            let detail: WorkerDetail =
                serde_json::from_str(&body).map_err(|e| format!("invalid JSON: {e}"))?;
            println!("restarted {} (state={})", detail.name, detail.state);
            Ok(())
        }
        CtlCommand::Reload => {
            let (status, body) = send_request(
                &args.socket,
                url,
                Method::POST,
                "/sisyphus/v1/admin/manager/reload",
                timeout,
            )
            .await?;
            let body = ensure_success(status, body)?;
            let summary: ReloadSummary =
                serde_json::from_str(&body).map_err(|e| format!("invalid JSON: {e}"))?;
            println!(
                "reloaded: added={} updated={} draining={} total={}",
                summary.added, summary.updated, summary.draining, summary.total_workers
            );
            for w in summary.warnings {
                eprintln!("warning: {w}");
            }
            Ok(())
        }
        CtlCommand::Pause => {
            let (status, body) = send_request(
                &args.socket,
                url,
                Method::POST,
                "/sisyphus/v1/admin/manager/stop",
                timeout,
            )
            .await?;
            let _ = ensure_success(status, body)?;
            println!("manager paused");
            Ok(())
        }
        CtlCommand::Resume => {
            let (status, body) = send_request(
                &args.socket,
                url,
                Method::POST,
                "/sisyphus/v1/admin/manager/start",
                timeout,
            )
            .await?;
            let _ = ensure_success(status, body)?;
            println!("manager resumed");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_base_url;

    #[test]
    fn parses_valid_and_invalid_base_urls() {
        assert_eq!(
            parse_base_url("http://127.0.0.1:7001").unwrap(),
            ("127.0.0.1:7001".to_owned(), "127.0.0.1:7001".to_owned())
        );
        assert_eq!(
            parse_base_url("http://localhost/").unwrap(),
            ("localhost:80".to_owned(), "localhost".to_owned())
        );
        assert_eq!(
            parse_base_url("http://[::1]:7001").unwrap(),
            ("[::1]:7001".to_owned(), "[::1]:7001".to_owned())
        );
        assert!(parse_base_url("https://127.0.0.1:7001").is_err());
        assert!(parse_base_url("127.0.0.1:7001").is_err());
        assert!(parse_base_url("http://127.0.0.1:7001/extra").is_err());
    }
}

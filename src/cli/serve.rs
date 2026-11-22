use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, ValueEnum};
use sisyphus_schema::config::{Backend, CliOverrides, Config, LogLevel};
use tokio::sync::watch;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::http_api::{ApiState, admin_router, exporter_router, public_router};
use crate::listen::listen_tcp;
use crate::manager::Manager;
use crate::sd_notify;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum BackendArg {
    Local,
    Systemd,
}

impl From<BackendArg> for Backend {
    fn from(value: BackendArg) -> Self {
        match value {
            BackendArg::Local => Backend::Local,
            BackendArg::Systemd => Backend::Systemd,
        }
    }
}

#[derive(Debug, Clone, Default, Args)]
pub struct ServeArgs {
    /// Path to the canonical TOML configuration file.
    #[arg(
        short = 'c',
        long = "conf",
        visible_alias = "config",
        value_name = "FILE"
    )]
    pub config: Option<PathBuf>,

    /// Override checkpoint file path.
    #[arg(long = "checkpoint", value_name = "FILE")]
    pub checkpoint: Option<PathBuf>,

    /// Override execution backend (`local` or `systemd`).
    #[arg(long = "backend", value_enum)]
    pub backend: Option<BackendArg>,

    /// Override systemd service template name (e.g. `sisyphus-sync@.service`; no `%` specifiers).
    #[arg(long = "systemd-template", value_name = "TEMPLATE")]
    pub systemd_template: Option<String>,

    /// Override systemd slice name (e.g. `sisyphus-sync.slice`).
    #[arg(long = "systemd-slice", value_name = "SLICE")]
    pub systemd_slice: Option<String>,

    /// Override durable runlog directory path.
    #[arg(long = "runs-dir", value_name = "DIR")]
    pub runs_dir: Option<PathBuf>,

    /// Override JSON API TCP listen address(es), comma-separated.
    #[arg(short = 'j', long = "jsonapi", value_name = "ADDR[,ADDR...]")]
    pub jsonapi: Option<String>,

    /// Override admin Unix socket path (mode 0600).
    #[arg(long = "unix-socket", value_name = "PATH")]
    pub unix_socket: Option<PathBuf>,

    /// Optional dedicated TCP admin listen address.
    #[arg(long = "admin-address", value_name = "ADDR")]
    pub admin_address: Option<String>,

    /// Force TCP JSON API listeners to mount ONLY the public summary route.
    #[arg(long = "public-only-tcp")]
    pub public_only_tcp: Option<bool>,

    /// Override Prometheus exporter TCP listen address(es), comma-separated.
    #[arg(short = 'e', long = "exporter", value_name = "ADDR[,ADDR...]")]
    pub exporter: Option<String>,

    /// Override log level (`error`, `warn`, `info`, `debug`, `trace`).
    #[arg(long = "log-level", value_name = "LEVEL")]
    pub log_level: Option<String>,
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn parse_log_level(raw: &str) -> Result<LogLevel, String> {
    match raw.to_ascii_lowercase().as_str() {
        "error" => Ok(LogLevel::Error),
        "warn" | "warning" => Ok(LogLevel::Warn),
        "info" => Ok(LogLevel::Info),
        "debug" => Ok(LogLevel::Debug),
        "trace" => Ok(LogLevel::Trace),
        _ => Err(format!(
            "invalid --log-level {raw:?}; expected error, warn, info, debug, or trace"
        )),
    }
}

fn init_tracing(level: LogLevel) {
    let default_level = match level {
        LogLevel::Error => "error",
        LogLevel::Warn => "warn",
        LogLevel::Info => "info",
        LogLevel::Debug => "debug",
        LogLevel::Trace => "trace",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

pub async fn run(args: ServeArgs) -> Result<(), String> {
    let config_path = args
        .config
        .ok_or_else(|| "missing required configuration file (`-c <FILE>`)".to_owned())?;

    let log_level_override = match args.log_level.as_deref() {
        Some(raw) => Some(parse_log_level(raw)?),
        None => None,
    };

    let overrides = CliOverrides {
        checkpoint: args.checkpoint,
        backend: args.backend.map(Into::into),
        systemd_template: args.systemd_template,
        systemd_slice: args.systemd_slice,
        runs_dir: args.runs_dir,
        json_api_addresses: args.jsonapi.as_deref().map(split_csv),
        unix_socket: args.unix_socket,
        admin_address: args.admin_address,
        public_only_tcp: args.public_only_tcp,
        exporter_addresses: args.exporter.as_deref().map(split_csv),
        log_level: log_level_override,
    };

    let config = Config::load_file(&config_path, &overrides)
        .map_err(|err| format!("failed to load config {}: {err}", config_path.display()))?;

    init_tracing(config.log_level);

    info!(
        config = %config_path.display(),
        backend = ?config.executor.backend,
        workers = config.repos.len(),
        concurrent_limit = config.concurrent_limit,
        "starting Sisyphus"
    );

    let json_api_addrs: Vec<String> = config
        .json_api
        .effective_addresses()
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();
    let public_only_tcp = config.json_api.effective_public_only_tcp();
    let admin_address = config.json_api.admin_address.clone();
    let unix_socket = config.json_api.unix_socket.clone();
    let exporter_addrs: Vec<String> = config
        .effective_exporter_addresses()
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();

    let manager: Arc<Manager> = match config.executor.backend {
        Backend::Systemd => {
            #[cfg(target_os = "linux")]
            {
                let dbus = crate::systemd::dbus::DbusSystemdClient::connect_system()
                    .await
                    .map_err(|err| format!("failed to connect to systemd D-Bus: {err}"))?;
                Manager::new_systemd(config, Some(config_path), overrides, Arc::new(dbus))?
            }
            #[cfg(not(target_os = "linux"))]
            {
                return Err("executor.backend = \"systemd\" is only supported on Linux".to_owned());
            }
        }
        Backend::Local => Manager::new_local(config, Some(config_path), overrides),
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let api_state = ApiState {
        manager: manager.clone(),
        shutdown_tx: shutdown_tx.clone(),
    };

    let mut server_handles = Vec::new();

    // 1. Bind bridge-facing / public TCP JSON API listener(s).
    for addr in json_api_addrs {
        let listener = listen_tcp(&addr)
            .map_err(|err| format!("failed to bind JSON API listener {addr:?}: {err}"))?;
        info!(address = %addr, public_only_tcp, "JSON API listening");
        let app = if public_only_tcp {
            public_router(api_state.clone())
        } else {
            admin_router(api_state.clone())
        };
        let mut rx = shutdown_rx.clone();
        server_handles.push(tokio::spawn(async move {
            let res = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await;
            if let Err(err) = res {
                error!(address = %addr, error = %err, "JSON API server exited with error");
            }
        }));
    }

    // 2. Bind optional dedicated TCP admin listener.
    if let Some(addr) = admin_address {
        let listener = listen_tcp(&addr)
            .map_err(|err| format!("failed to bind admin TCP listener {addr:?}: {err}"))?;
        info!(address = %addr, "admin TCP API listening");
        let app = admin_router(api_state.clone());
        let mut rx = shutdown_rx.clone();
        server_handles.push(tokio::spawn(async move {
            let res = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await;
            if let Err(err) = res {
                error!(address = %addr, error = %err, "admin TCP server exited with error");
            }
        }));
    }

    // 3. Bind optional root-owned `0600` Unix admin socket.
    #[cfg(unix)]
    let unix_socket_cleanup = if let Some(sock_path) = unix_socket {
        let listener = crate::listen::listen_unix(&sock_path)
            .map_err(|err| format!("failed to bind admin Unix socket {sock_path:?}: {err}"))?;
        info!(socket = %sock_path.display(), "admin Unix socket listening (mode 0600)");
        let app = admin_router(api_state.clone());
        let mut rx = shutdown_rx.clone();
        let sock_log = sock_path.clone();
        server_handles.push(tokio::spawn(async move {
            let res = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await;
            if let Err(err) = res {
                error!(socket = %sock_log.display(), error = %err, "admin Unix socket server exited with error");
            }
        }));
        Some(sock_path)
    } else {
        None
    };

    // 4. Bind Prometheus exporter listener(s).
    for addr in exporter_addrs {
        let listener = listen_tcp(&addr)
            .map_err(|err| format!("failed to bind exporter listener {addr:?}: {err}"))?;
        info!(address = %addr, "Prometheus exporter listening");
        let app = exporter_router(manager.clone());
        let mut rx = shutdown_rx.clone();
        server_handles.push(tokio::spawn(async move {
            let res = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx.wait_for(|v| *v).await;
                })
                .await;
            if let Err(err) = res {
                error!(address = %addr, error = %err, "exporter server exited with error");
            }
        }));
    }

    // 5. Spawn Unix signal handlers (SIGTERM/SIGINT -> graceful shutdown, SIGHUP -> reload).
    spawn_signal_handlers(manager.clone(), shutdown_tx.clone());

    // Notify systemd readiness once all listeners are bound.
    sd_notify::notify_ready();

    // Run scheduler loop until shutdown is signaled.
    manager.run(shutdown_rx).await;

    sd_notify::notify_stopping();
    for handle in server_handles {
        let _ = handle.await;
    }

    #[cfg(unix)]
    if let Some(sock_path) = unix_socket_cleanup {
        let _ = std::fs::remove_file(sock_path);
    }

    Ok(())
}

#[cfg(unix)]
fn spawn_signal_handlers(manager: Arc<Manager>, shutdown_tx: watch::Sender<bool>) {
    use tokio::signal::unix::{SignalKind, signal};

    tokio::spawn(async move {
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(err) => {
                warn!(error = %err, "failed to install SIGTERM handler");
                return;
            }
        };
        let mut sigint = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(err) => {
                warn!(error = %err, "failed to install SIGINT handler");
                return;
            }
        };
        let mut sighup = match signal(SignalKind::hangup()) {
            Ok(s) => s,
            Err(err) => {
                warn!(error = %err, "failed to install SIGHUP handler");
                return;
            }
        };

        loop {
            tokio::select! {
                _ = sigterm.recv() => {
                    info!("received SIGTERM; initiating graceful shutdown");
                    let _ = shutdown_tx.send(true);
                    break;
                }
                _ = sigint.recv() => {
                    info!("received SIGINT; initiating graceful shutdown");
                    let _ = shutdown_tx.send(true);
                    break;
                }
                _ = sighup.recv() => {
                    info!("received SIGHUP; reloading configuration from file");
                    if let Err(err) = manager.reload_from_file().await {
                        error!(error = %err, "SIGHUP config reload failed");
                    }
                }
            }
        }
    });
}

#[cfg(not(unix))]
fn spawn_signal_handlers(_manager: Arc<Manager>, shutdown_tx: watch::Sender<bool>) {
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = shutdown_tx.send(true);
    });
}

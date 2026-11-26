pub mod ctl;
pub mod exec;
pub mod record;
pub mod serve;

use clap::{Parser, Subcommand};

use self::ctl::CtlArgs;
use self::exec::ExecArgs;
use self::record::RecordArgs;
use self::serve::ServeArgs;

#[derive(Debug, Parser)]
#[command(
    name = "sisyphus",
    version,
    about = "SJTUG mirror synchronization manager, in-place launcher, and systemd control CLI",
    disable_version_flag = true,
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Print version information.
    #[arg(short = 'v', short_alias = 'V', long = "version", action = clap::ArgAction::Version)]
    pub version: Option<bool>,

    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Default `serve` mode flags when invoked as `sisyphus -c <config>` without a subcommand.
    #[command(flatten)]
    pub serve: ServeArgs,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run the Sisyphus scheduling daemon, HTTP API, and Prometheus exporter.
    Serve(ServeArgs),
    /// Resolve a repository from TOML config and exec its sync script in place.
    Exec(ExecArgs),
    /// Write a durable completion record for a systemd sync job (invoked from ExecStopPost=).
    Record(RecordArgs),
    /// Inspect and control a running Sisyphus daemon over its admin Unix socket.
    Ctl(CtlArgs),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parses_all_cli_invocation_forms() {
        // Legacy default serve mode: `sisyphus -c /config.local.toml`
        let cli = Cli::try_parse_from(["sisyphus", "-c", "/config.local.toml"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.serve.config, Some(PathBuf::from("/config.local.toml")));

        // Explicit `sisyphus serve` with all host flags
        let cli = Cli::try_parse_from([
            "sisyphus",
            "serve",
            "-c",
            "/etc/sisyphus/config.toml",
            "--checkpoint",
            "/var/lib/mirror/sisyphus/checkpoint.json",
            "--backend",
            "systemd",
            "--systemd-template",
            "sisyphus-sync@.service",
            "--systemd-slice",
            "sisyphus-sync.slice",
            "--runs-dir",
            "/var/lib/mirror/sisyphus/runs",
            "--public-api-listen",
            "172.31.0.1:7001",
            "--admin-unix-socket",
            "/run/sisyphus/sisyphus.sock",
            "--metrics-listen",
            "127.0.0.1:8081,172.31.0.1:8081",
        ])
        .unwrap();
        let Some(Commands::Serve(args)) = cli.command else {
            panic!("expected Serve subcommand");
        };
        assert_eq!(
            args.config,
            Some(PathBuf::from("/etc/sisyphus/config.toml"))
        );
        assert_eq!(
            args.systemd_template.as_deref(),
            Some("sisyphus-sync@.service")
        );
        assert_eq!(
            args.metrics_listen.as_deref(),
            Some("127.0.0.1:8081,172.31.0.1:8081")
        );
        assert_eq!(args.public_api_listen.as_deref(), Some("172.31.0.1:7001"));
        assert_eq!(
            args.admin_unix_socket,
            Some(PathBuf::from("/run/sisyphus/sisyphus.sock"))
        );

        // `sisyphus exec` with --instance
        let cli = Cli::try_parse_from([
            "sisyphus",
            "exec",
            "-c",
            "/config.toml",
            "--instance",
            "a_s__b",
        ])
        .unwrap();
        let Some(Commands::Exec(args)) = cli.command else {
            panic!("expected Exec subcommand");
        };
        assert_eq!(args.config, PathBuf::from("/config.toml"));
        assert_eq!(args.instance.as_deref(), Some("a_s__b"));
        assert!(args.repo.is_none());

        // `sisyphus exec` with literal repo
        let cli = Cli::try_parse_from(["sisyphus", "exec", "-c", "/config.toml", "kali"]).unwrap();
        let Some(Commands::Exec(args)) = cli.command else {
            panic!("expected Exec subcommand");
        };
        assert_eq!(args.repo.as_deref(), Some("kali"));
        assert!(args.instance.is_none());

        // `sisyphus record`
        let cli = Cli::try_parse_from([
            "sisyphus",
            "record",
            "--runs-dir",
            "/var/lib/mirror/sisyphus/runs",
            "--unit",
            "sisyphus-sync@a_s__b.service",
            "a_s__b",
        ])
        .unwrap();
        let Some(Commands::Record(args)) = cli.command else {
            panic!("expected Record subcommand");
        };
        assert_eq!(
            args.runs_dir,
            PathBuf::from("/var/lib/mirror/sisyphus/runs")
        );
        assert_eq!(args.unit, "sisyphus-sync@a_s__b.service");
        assert_eq!(args.instance, "a_s__b");

        // `sisyphus ctl`
        let cli = Cli::try_parse_from([
            "sisyphus",
            "ctl",
            "--socket",
            "/run/sisyphus/sisyphus.sock",
            "start",
            "a/_b",
            "--force",
        ])
        .unwrap();
        let Some(Commands::Ctl(args)) = cli.command else {
            panic!("expected Ctl subcommand");
        };
        assert_eq!(args.socket, PathBuf::from("/run/sisyphus/sisyphus.sock"));
    }
}

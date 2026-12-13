pub mod config;
pub mod ctl;
pub mod exec;
pub mod record;
pub mod serve;

use clap::{Parser, Subcommand};

use self::config::ConfigArgs;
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
    args_conflicts_with_subcommands = true,
    arg_required_else_help = true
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
    /// Resolve a repository from KDL config and exec its sync script in place.
    Exec(ExecArgs),
    /// Write a durable completion record for a systemd sync job (invoked from ExecStopPost=).
    Record(RecordArgs),
    /// Inspect and control a running Sisyphus daemon over its admin Unix socket.
    Ctl(CtlArgs),
    /// Validate or inspect layered KDL configuration files.
    Config(ConfigArgs),
    /// Generate shell completion scripts to stdout.
    Completions {
        /// Target shell (`zsh`, `bash`, `fish`, etc.).
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn bare_sisyphus_displays_help() {
        let err = Cli::try_parse_from(["sisyphus"]).unwrap_err();
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    #[test]
    fn parses_all_cli_invocation_forms() {
        // Legacy default serve mode: `sisyphus -c /config.kdl`
        let cli = Cli::try_parse_from(["sisyphus", "-c", "/config.kdl"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.serve.config, vec![PathBuf::from("/config.kdl")]);

        // Repeatable `-c` layering on `sisyphus serve`
        let cli = Cli::try_parse_from([
            "sisyphus",
            "serve",
            "-c",
            "/etc/sisyphus/runtime.kdl",
            "-c",
            "/etc/sisyphus/templates.kdl",
            "-c",
            "/etc/sisyphus/config.kdl",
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
            vec![
                PathBuf::from("/etc/sisyphus/runtime.kdl"),
                PathBuf::from("/etc/sisyphus/templates.kdl"),
                PathBuf::from("/etc/sisyphus/config.kdl"),
            ]
        );
        assert_eq!(
            args.systemd_template.as_deref(),
            Some("sisyphus-sync@.service")
        );

        // `sisyphus exec` with repeatable `-c`, `--dry-run`, and `--instance`
        let cli = Cli::try_parse_from([
            "sisyphus",
            "exec",
            "-c",
            "/templates.kdl",
            "-c",
            "/config.kdl",
            "--dry-run",
            "--instance",
            "a_s__b",
        ])
        .unwrap();
        let Some(Commands::Exec(args)) = cli.command else {
            panic!("expected Exec subcommand");
        };
        assert_eq!(
            args.config,
            vec![
                PathBuf::from("/templates.kdl"),
                PathBuf::from("/config.kdl")
            ]
        );
        assert!(args.dry_run);
        assert_eq!(args.instance.as_deref(), Some("a_s__b"));
        assert!(args.repo.is_none());

        // `sisyphus config check`
        let cli = Cli::try_parse_from([
            "sisyphus",
            "config",
            "check",
            "-c",
            "/a.kdl",
            "-c",
            "/b.kdl",
        ])
        .unwrap();
        assert!(matches!(cli.command, Some(Commands::Config(_))));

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
        assert_eq!(args.unit, "sisyphus-sync@a_s__b.service");

        // `sisyphus ctl`
        let cli = Cli::try_parse_from([
            "sisyphus",
            "ctl",
            "--socket",
            "/run/sisyphus/sisyphus.sock",
            "--timeout",
            "5s",
            "start",
            "a/_b",
            "--force",
        ])
        .unwrap();
        let Some(Commands::Ctl(args)) = cli.command else {
            panic!("expected Ctl subcommand");
        };
        assert_eq!(args.socket, PathBuf::from("/run/sisyphus/sisyphus.sock"));
        assert_eq!(args.timeout, "5s");
    }
}

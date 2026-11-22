use std::path::PathBuf;

use clap::{ArgGroup, Args};
use sisyphus_schema::config::{CliOverrides, Config};

use crate::executil::{RepoSelector, exec_repo, resolve_repo};

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("repo_identity")
        .required(true)
        .multiple(false)
        .args(["instance", "repo"])
))]
pub struct ExecArgs {
    /// Path to the canonical TOML configuration file.
    #[arg(
        short = 'c',
        long = "config",
        visible_alias = "conf",
        value_name = "FILE"
    )]
    pub config: PathBuf,

    /// Systemd-encoded instance name (e.g. from `--instance %i`); always decoded reversibly.
    #[arg(long = "instance", value_name = "ENCODED")]
    pub instance: Option<String>,

    /// Literal repository name (exact match, never decoded).
    #[arg(value_name = "REPO")]
    pub repo: Option<String>,

    /// Allow executing a repository marked `disabled = true`.
    #[arg(long = "allow-disabled")]
    pub allow_disabled: bool,
}

pub fn run(args: ExecArgs) -> Result<(), String> {
    let config = Config::load_file(&args.config, &CliOverrides::default())
        .map_err(|err| format!("failed to load config: {err}"))?;

    let selector = match (&args.instance, &args.repo) {
        (Some(encoded), None) => RepoSelector::Instance(encoded),
        (None, Some(literal)) => RepoSelector::Literal(literal),
        _ => unreachable!("clap ArgGroup enforces exactly one of --instance or REPO"),
    };

    let repo = resolve_repo(&config.repos, selector, args.allow_disabled)
        .map_err(|err| err.to_string())?;

    let err = exec_repo(repo);
    Err(err.to_string())
}

use std::path::PathBuf;

use clap::{ArgAction, ArgGroup, Args};
use sisyphus_schema::config::{CliOverrides, Config};

use crate::executil::{
    RepoSelector, build_sync_env_vars, exec_repo, prepare_command, resolve_repo,
};

#[derive(Debug, Args)]
#[command(group(
    ArgGroup::new("repo_identity")
        .required(true)
        .multiple(false)
        .args(["instance", "repo"])
))]
pub struct ExecArgs {
    /// Path(s) to KDL configuration file(s); may be repeated to layer files in order.
    #[arg(
        short = 'c',
        long = "config",
        visible_alias = "conf",
        value_name = "FILE",
        action = ArgAction::Append,
        required = true
    )]
    pub config: Vec<PathBuf>,

    /// Systemd-encoded instance name (e.g. from `--instance %i`); always decoded reversibly.
    #[arg(long = "instance", value_name = "ENCODED")]
    pub instance: Option<String>,

    /// Literal repository name (exact match, never decoded).
    #[arg(value_name = "REPO")]
    pub repo: Option<String>,

    /// Allow executing a repository marked `sync enabled=#false`.
    #[arg(long = "allow-disabled")]
    pub allow_disabled: bool,

    /// Print the resolved executable, argv, and `SISYPHUS_*` environment as JSON without executing.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

pub fn run(args: ExecArgs) -> Result<(), String> {
    let config = Config::load_files(&args.config, &CliOverrides::default())
        .map_err(|err| format!("failed to load config: {err}"))?;

    let selector = match (&args.instance, &args.repo) {
        (Some(encoded), None) => RepoSelector::Instance(encoded),
        (None, Some(literal)) => RepoSelector::Literal(literal),
        _ => unreachable!("clap ArgGroup enforces exactly one of --instance or REPO"),
    };

    let repo = resolve_repo(&config.repos, selector, args.allow_disabled)
        .map_err(|err| err.to_string())?;

    if args.dry_run {
        let prepared = prepare_command(repo, std::iter::empty::<(&str, &str)>())
            .map_err(|err| err.to_string())?;
        let sisyphus_env = build_sync_env_vars(repo);
        let summary = serde_json::json!({
            "repo": repo.name,
            "program": prepared.program,
            "args": prepared.args,
            "rlimit_mem_bytes": prepared.rlimit_mem_bytes,
            "env": sisyphus_env,
        });
        let rendered = serde_json::to_string_pretty(&summary)
            .map_err(|err| format!("failed to serialize dry-run summary: {err}"))?;
        println!("{rendered}");
        return Ok(());
    }

    let err = exec_repo(repo);
    Err(err.to_string())
}

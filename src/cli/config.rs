use std::path::PathBuf;

use clap::{ArgAction, Args, Subcommand};
use sisyphus_schema::config::{CliOverrides, Config, SyncType};

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Parse, layer, and validate one or more KDL configuration files.
    Check {
        /// Path(s) to KDL configuration file(s); may be repeated to layer files in order.
        #[arg(
            short = 'c',
            long = "config",
            visible_alias = "conf",
            value_name = "FILE",
            action = ArgAction::Append,
            required = true
        )]
        config: Vec<PathBuf>,
    },
    /// Print the fully resolved configuration (or a single repository) as JSON.
    Show {
        /// Path(s) to KDL configuration file(s); may be repeated to layer files in order.
        #[arg(
            short = 'c',
            long = "config",
            visible_alias = "conf",
            value_name = "FILE",
            action = ArgAction::Append,
            required = true
        )]
        config: Vec<PathBuf>,

        /// Optional repository name to inspect.
        #[arg(long = "repo", value_name = "NAME")]
        repo: Option<String>,
    },
}

pub fn run(args: ConfigArgs) -> Result<(), String> {
    match args.command {
        ConfigCommand::Check { config } => {
            let resolved = Config::load_files(&config, &CliOverrides::default())
                .map_err(|err| err.to_string())?;
            let command_count = resolved
                .repos
                .iter()
                .filter(|r| r.sync.sync_type == SyncType::Command)
                .count();
            let external_count = resolved.repos.len() - command_count;
            let paused_count = resolved
                .repos
                .iter()
                .filter(|r| r.sync.sync_type == SyncType::Command && !r.sync.enabled)
                .count();
            println!(
                "OK: {} repos ({} command, {} external, {} paused)",
                resolved.repos.len(),
                command_count,
                external_count,
                paused_count
            );
            Ok(())
        }
        ConfigCommand::Show { config, repo } => {
            let resolved = Config::load_files(&config, &CliOverrides::default())
                .map_err(|err| err.to_string())?;
            let rendered = if let Some(name) = repo {
                let entry = resolved
                    .find_repo(&name)
                    .ok_or_else(|| format!("repository {name:?} not found"))?;
                serde_json::to_string_pretty(entry)
            } else {
                serde_json::to_string_pretty(&resolved)
            }
            .map_err(|err| format!("failed to serialize resolved config: {err}"))?;
            println!("{rendered}");
            Ok(())
        }
    }
}

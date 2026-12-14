use std::io;
use std::process::ExitCode;

use clap::{CommandFactory, Parser};
use sisyphus::cli::{Cli, Commands, config, ctl, exec, record, serve};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.command {
        Some(Commands::Exec(args)) => exec::run(args),
        Some(Commands::Record(args)) => run_async(record::run(args)),
        Some(Commands::Ctl(args)) => run_async(ctl::run(args)),
        Some(Commands::Config(args)) => config::run(args),
        Some(Commands::Completions { shell }) => {
            let mut cmd = Cli::command();
            clap_complete::generate(shell, &mut cmd, "sisyphus", &mut io::stdout());
            Ok(())
        }
        Some(Commands::Serve(args)) => run_async(serve::run(args)),
        None => run_async(serve::run(cli.serve)),
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("sisyphus: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_async<F>(fut: F) -> Result<(), String>
where
    F: std::future::Future<Output = Result<(), String>>,
{
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("failed to build tokio runtime: {err}"))?;
    rt.block_on(fut)
}

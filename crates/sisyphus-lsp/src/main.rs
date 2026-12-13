use std::path::PathBuf;

use lsp_server::Connection;
use lsp_types::InitializeParams;

fn parse_args() -> Result<Vec<PathBuf>, String> {
    let mut templates = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "sisyphus-lsp {}\n\nLanguage Server Protocol (LSP) server for Sisyphus KDL v2.0.0 configurations.\n\nUsage:\n  sisyphus-lsp [--templates <path>]...\n\nOptions:\n  -t, --templates <path>  Extra KDL template file to preload (repeatable)\n  -V, --version           Print version\n  -h, --help              Print help",
                    env!("CARGO_PKG_VERSION")
                );
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("sisyphus-lsp {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-t" | "--templates" => {
                let Some(path) = args.next() else {
                    return Err(format!("missing value for `{arg}`"));
                };
                templates.push(PathBuf::from(path));
            }
            other => {
                return Err(format!("unexpected argument: `{other}`"));
            }
        }
    }
    Ok(templates)
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let cli_templates = match parse_args() {
        Ok(t) => t,
        Err(msg) => {
            eprintln!("sisyphus-lsp: {msg}");
            std::process::exit(2);
        }
    };

    let (connection, io_threads) = Connection::stdio();
    let capabilities = serde_json::to_value(sisyphus_lsp::server_capabilities())?;
    let init_params_value = connection.initialize(capabilities)?;
    let init_params: InitializeParams = serde_json::from_value(init_params_value)?;

    sisyphus_lsp::run_server(&connection, init_params, cli_templates)?;
    drop(connection);
    io_threads.join()?;
    Ok(())
}

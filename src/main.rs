use std::io::Write as _;
use std::process::ExitCode;

use clap::{CommandFactory as _, FromArgMatches as _};

use chibitempo::cli::ServerSub;
use chibitempo::config::{Cli, Command};
use chibitempo::{cli, server};

fn main() -> ExitCode {
    let matches = match Cli::command().try_get_matches() {
        Ok(m) => m,
        Err(e) => {
            let args: Vec<String> = std::env::args_os()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            if let Some(json) = cli::usage_error_json(&args, &e) {
                eprintln!("{json}");
                return ExitCode::from(2);
            }
            e.exit();
        }
    };
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let result = match cli.command {
        Command::Serve(args) => server::init_logging(args.log_format, args.log.as_deref())
            .and_then(|()| {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(args.threads as usize)
                    .max_blocking_threads(32)
                    .thread_name("chibitempo")
                    .enable_all()
                    .build()?;
                runtime.block_on(server::serve(*args))
            }),
        Command::Server(ServerSub::StartDev(args)) => server::start_dev(&args),
        Command::Openapi { output } => print_openapi(output),
        Command::Healthcheck { addr, timeout } => server::healthcheck(addr, timeout),
        Command::Backup { db, dest } => server::backup(&db, &dest).map(|()| {
            eprintln!("backup written to {}", dest.display());
        }),
        Command::Restore { db, backup } => server::restore(&backup, &db).map(|kept| {
            eprintln!("{} restored from {}", db.display(), backup.display());
            if let Some(kept) = kept {
                eprintln!("the previous database was kept as {}", kept.display());
            }
        }),
        client => return cli::run(client, &matches),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn print_openapi(output: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let mut json = chibitempo::http::openapi().to_pretty_json()?;
    json.push('\n');
    match output {
        Some(path) => std::fs::write(&path, json)?,
        None => std::io::stdout().write_all(json.as_bytes())?,
    }
    Ok(())
}

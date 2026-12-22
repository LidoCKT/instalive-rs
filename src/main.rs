use clap::Parser;
use instalive::cli::{normalize_legacy_args, run_action, Cli};
use instalive::downloader::{set_interrupted, InterruptedError};
use instalive::{log, log_error, log_warn};
use std::io::{self, Write};
use std::process::ExitCode;

fn pause_before_exit() {
    print!("\nPress Enter to exit...");
    let _ = io::stdout().flush();
    let mut dummy = String::new();
    let _ = io::stdin().read_line(&mut dummy);
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().collect();
    let mut normalized = Vec::with_capacity(raw_args.len());
    if let Some(program) = raw_args.first() {
        normalized.push(program.clone());
        normalized.extend(normalize_legacy_args(&raw_args[1..]));
    }
    let args = Cli::parse_from(normalized);
    let interactive = args.url.is_none();
    log::init(args.verbose);

    let _ = ctrlc::set_handler(|| {
        set_interrupted();
    });

    let code = match run_action(&args) {
        Ok(code) => ExitCode::from(code as u8),
        Err(err) => {
            if err.is::<InterruptedError>() {
                log_warn!("Interrupted; completed fragments were kept");
                ExitCode::from(130)
            } else {
                log_error!("{}", err);
                if args.verbose > 0 {
                    log_error!("Detailed failure: {:#}", err);
                }
                ExitCode::from(1)
            }
        }
    };

    if interactive {
        pause_before_exit();
    }
    code
}

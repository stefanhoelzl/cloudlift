//! cloudlift runs a command on a short-lived cloud machine as if it were local.

/// Prints a message from cloudlift itself. Unlike `eprintln!` it never panics, because a closed
/// terminal must not prevent the machine from being deleted.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "cloudlift: {}", format_args!($($arg)*));
    }};
}
pub(crate) use say;

mod aws;
mod cli;
mod git;
mod run;
mod settings;
mod ssh;
mod sync;

use clap::Parser;

fn main() {
    let args = match cli::Cli::parse().command {
        cli::Command::Run(args) => args,
        cli::Command::Version => {
            println!("cloudlift {}", cli::VERSION);
            return;
        }
    };
    // Before anything is launched.
    let env = match cli::resolve_env(&args.env) {
        Ok(env) => env,
        Err(e) => {
            say!("error: {e:#}");
            std::process::exit(2);
        }
    };
    let runtime = tokio::runtime::Runtime::new().expect("the async runtime starts");
    let code = runtime.block_on(run::run(args, env));
    // Don't wait for background threads, for example a slow IP address lookup.
    runtime.shutdown_background();
    std::process::exit(code);
}

//! The command line.

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::time::Duration;

/// The version number and the git commit, from build.rs.
pub const VERSION: &str = env!("CLOUDLIFT_VERSION");

#[derive(Parser)]
#[command(version = VERSION, about, after_help = concat!("cloudlift ", env!("CLOUDLIFT_VERSION")))]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run a command on a short-lived cloud machine
    Run(RunArgs),
    /// Print version
    Version,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
pub enum Arch {
    X86,
    Arm,
}

#[derive(Args, Clone)]
pub struct RunArgs {
    /// Minimum number of vCPUs
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u32).range(1..))]
    pub vcpu: u32,

    /// Minimum memory in GB
    #[arg(long, value_name = "GB", default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..=100_000))]
    pub memory: u32,

    /// CPU architecture
    #[arg(long, value_enum, default_value = "x86")]
    pub arch: Arch,

    /// Exact instance type
    #[arg(long, value_name = "TYPE", conflicts_with_all = ["vcpu", "memory", "arch"])]
    pub instance: Option<String>,

    /// Disk size in GB
    #[arg(long, value_name = "GB", default_value_t = 50, value_parser = clap::value_parser!(u32).range(30..=16_000))]
    pub disk: u32,

    /// Linux Docker image to run the command in
    #[arg(long, default_value = "ubuntu:latest")]
    pub image: String,

    /// Time limit from launch: covers startup, upload and the command
    #[arg(long, default_value = "30m", value_parser = parse_timeout)]
    pub timeout: Duration,

    /// Folder to sync and run in
    #[arg(long, value_name = "PATH", default_value = ".")]
    pub workdir: std::path::PathBuf,

    /// Also upload gitignored files that match this gitignore-style pattern
    #[arg(long, value_name = "PATTERN")]
    pub upload: Vec<String>,

    /// Also bring back gitignored results that match this gitignore-style pattern
    #[arg(long, value_name = "PATTERN")]
    pub download: Vec<String>,

    /// Environment variable for the job; without a value it is taken from the local shell
    #[arg(long, value_name = "VAR[=VALUE]")]
    pub env: Vec<String>,

    /// The command and its arguments. A single quoted argument like 'make && make test' runs in a
    /// shell
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

fn parse_timeout(s: &str) -> Result<Duration, String> {
    let d = humantime::parse_duration(s).map_err(|e| e.to_string())?;
    if d.is_zero() || d > Duration::from_secs(7 * 24 * 3600) {
        return Err("must be between 1s and 7days".into());
    }
    Ok(d)
}

/// Turns the `--env` options into `NAME=VALUE` pairs. Error messages never contain values.
pub fn resolve_env(options: &[String]) -> Result<Vec<String>> {
    options
        .iter()
        .map(|o| match o.split_once('=') {
            Some(("", _)) => bail!("--env needs a variable name before the '='"),
            Some(_) => Ok(o.clone()),
            None => {
                let value = std::env::var(o)
                    .with_context(|| format!("--env {o}: the variable isn't set in this shell"))?;
                Ok(format!("{o}={value}"))
            }
        })
        .collect()
}

/// What to run in the container. Several arguments run exactly as they are. A single argument
/// that is more than a plain program name runs in a shell.
pub fn resolve_command(command: &[String]) -> Vec<String> {
    let plain = |c: char| c.is_alphanumeric() || "_-./+:@%,".contains(c);
    match command {
        [line] if !line.chars().all(plain) => vec!["sh".into(), "-c".into(), line.clone()],
        _ => command.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(command: &[&str]) -> Vec<String> {
        resolve_command(&command.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn several_arguments_run_as_they_are() {
        assert_eq!(resolved(&["echo", "a && b", "$X"]), ["echo", "a && b", "$X"]);
        assert_eq!(resolved(&["/usr/bin/make"]), ["/usr/bin/make"]);
    }

    #[test]
    fn a_single_argument_with_shell_syntax_runs_in_a_shell() {
        for line in ["make && make test", "a|b", "echo $X", "make test"] {
            assert_eq!(resolved(&[line]), ["sh", "-c", line]);
        }
    }

    #[test]
    fn env_values_may_contain_equals_signs() {
        assert_eq!(resolve_env(&["A=b=c".into()]).unwrap(), ["A=b=c"]);
    }

    #[test]
    fn empty_env_names_are_rejected_without_printing_the_value() {
        let e = resolve_env(&["=secret".into()]).unwrap_err();
        assert!(!format!("{e:#}").contains("secret"));
    }
}

//! The command line.

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use std::time::Duration;

#[derive(Parser)]
#[command(version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run a command on a short-lived cloud machine
    Run(RunArgs),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
pub enum Arch {
    X86,
    Arm,
}

#[derive(Args)]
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

    /// Environment variable for the job; without a value it is taken from the local shell
    #[arg(long, value_name = "VAR[=VALUE]")]
    pub env: Vec<String>,

    /// The command and its arguments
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

#[cfg(test)]
mod tests {
    use super::*;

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

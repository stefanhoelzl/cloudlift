//! Fixed values, and the overrides that tests use. The AWS address is overridden with the
//! AWS SDK's own `AWS_ENDPOINT_URL`.

use std::{str::FromStr, time::Duration};

/// All AWS regions in the EU.
pub const REGIONS: [&str; 6] =
    ["eu-central-1", "eu-north-1", "eu-south-1", "eu-south-2", "eu-west-1", "eu-west-3"];

/// Extra time after the timeout for fetching results.
pub const RESULTS_ALLOWANCE: Duration = Duration::from_secs(600);

#[derive(Clone)]
pub struct Settings {
    /// Countdown that the machine starts with.
    pub startup_countdown: Duration,
    /// Countdown after each reset. Also how long cloudlift waits for a machine that doesn't answer.
    pub countdown: Duration,
    /// Time between two resets.
    pub reset_interval: Duration,
    pub ssh_port: u16,
    /// Service that returns the public IP address of this computer.
    pub ip_url: String,
}

impl Settings {
    pub fn load() -> Self {
        let secs = |name, default| Duration::from_secs(var(name, default));
        Settings {
            startup_countdown: secs("CLOUDLIFT_TEST_STARTUP_COUNTDOWN", 600),
            countdown: secs("CLOUDLIFT_TEST_COUNTDOWN", 300),
            reset_interval: secs("CLOUDLIFT_TEST_RESET_INTERVAL", 60),
            ssh_port: var("CLOUDLIFT_TEST_SSH_PORT", 22),
            ip_url: var("CLOUDLIFT_TEST_IP_URL", "https://checkip.amazonaws.com".to_string()),
        }
    }
}

fn var<T: FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

//! Fast test: the binary tells which commit it was built from.

use std::process::Command;

#[test]
fn version_and_help_show_the_commit() {
    let git = Command::new("git").args(["rev-parse", "--short", "HEAD"]).output().unwrap();
    let commit = String::from_utf8(git.stdout).unwrap();
    let expected = format!("cloudlift {} ({}", env!("CARGO_PKG_VERSION"), commit.trim());
    for option in ["--version", "version", "--help", "help"] {
        let out = Command::new(env!("CARGO_BIN_EXE_cloudlift")).arg(option).output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains(&expected), "{option}: {text}");
    }
}

//! Puts the git commit into the version, for example `0.1.0 (1a2b3c4)`.

use std::{path::Path, process::Command};

/// Everything that ends up in the binary.
const SOURCES: [&str; 5] = ["src", "machine", "build.rs", "Cargo.toml", "Cargo.lock"];

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("--no-optional-locks").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    for path in SOURCES {
        println!("cargo::rerun-if-changed={path}");
    }
    // Changes with every commit and checkout, also in worktrees.
    for name in ["HEAD", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--git-path", name])
            && Path::new(&path).exists()
        {
            println!("cargo::rerun-if-changed={path}");
        }
    }

    let mut version = env!("CARGO_PKG_VERSION").to_string();
    // Without git, for example in a source archive, there is only the version number.
    if let Some(commit) = git(&["rev-parse", "--short", "HEAD"]) {
        let status = git(&[&["status", "--porcelain", "--"], &SOURCES[..]].concat());
        let changed = if status.is_some_and(|s| !s.is_empty()) { ", modified" } else { "" };
        version += &format!(" ({commit}{changed})");
    }
    println!("cargo::rustc-env=CLOUDLIFT_VERSION={version}");
}

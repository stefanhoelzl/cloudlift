//! Calls to the local `git`, and how the machine can clone from the remote.

use anyhow::{Context, Result, bail};
use std::{
    ffi::OsStr,
    io::Write,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn command(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir).env("GIT_OPTIONAL_LOCKS", "0");
    // Set if cloudlift runs inside a git hook.
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_PREFIX"] {
        c.env_remove(name);
    }
    c
}

/// Runs a command with this input and returns its output if the exit code is accepted.
pub fn run(c: &mut Command, input: &[u8], accepted: &[i32]) -> Result<Vec<u8>> {
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("couldn't start {}", c.get_program().display()))?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let input = input.to_vec();
    // In a thread of its own, because the command may answer before it has read everything.
    let writer = std::thread::spawn(move || drop(stdin.write_all(&input)));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.code().is_some_and(|code| accepted.contains(&code)) {
        let what = c.get_args().skip(2).next().unwrap_or_default().display().to_string();
        bail!("git {what} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

pub fn output(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    run(command(dir).args(args), b"", &[0])
}

/// The output as one line, or `None` if the command fails or prints nothing.
pub fn line(dir: &Path, args: &[&str]) -> Option<String> {
    let text = String::from_utf8(output(dir, args).ok()?).ok()?;
    let text = text.trim_end_matches('\n');
    (!text.is_empty()).then(|| text.to_string())
}

/// Splits NUL-separated output into paths.
pub fn paths(output: &[u8]) -> impl Iterator<Item = PathBuf> + '_ {
    output.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| PathBuf::from(OsStr::from_bytes(p)))
}

pub fn join_nul<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<u8> {
    let parts = paths.into_iter().flat_map(|p| [p.as_os_str().as_bytes(), b"\0"]);
    parts.collect::<Vec<_>>().concat()
}

/// One way to clone on the machine.
#[derive(Default, PartialEq, Debug)]
pub struct CloneWay {
    pub url: String,
    pub user: String,
    pub password: String,
    /// Options for `ssh`, and the known keys of the git server.
    pub ssh: String,
    pub known_hosts: String,
}

pub enum Remote {
    Http { url: String, user: Option<String>, password: Option<String> },
    Ssh { url: String, destination: String, port: Option<String>, https: String },
}

/// The remote of the current branch, otherwise `origin`.
pub fn remote_url(root: &Path) -> Option<String> {
    let branch = line(root, &["symbolic-ref", "--short", "-q", "HEAD"]);
    let configured = branch
        .and_then(|b| line(root, &["config", &format!("branch.{b}.remote")]))
        .filter(|r| r != ".");
    line(root, &["remote", "get-url", configured.as_deref().unwrap_or("origin")])
}

/// Splits `https://user:password@host/path` into the address without them, and both.
fn split_user(url: &str) -> (String, Option<String>, Option<String>) {
    let Some((scheme, rest)) = url.split_once("://") else { return (url.into(), None, None) };
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let Some((who, host)) = host.rsplit_once('@') else { return (url.into(), None, None) };
    let (user, password) = match who.split_once(':') {
        Some((u, p)) => (u, Some(p.to_string())),
        None => (who, None),
    };
    (format!("{scheme}://{host}{path}"), Some(user.to_string()), password)
}

/// A remote address without a password in it, for the repo on the machine.
pub fn public_url(url: &str) -> String {
    if url.starts_with("http") { split_user(url).0 } else { url.to_string() }
}

pub fn parse_remote(url: &str) -> Option<Remote> {
    if url.starts_with("https://") || url.starts_with("http://") {
        let (url, user, password) = split_user(url);
        return Some(Remote::Http { url, user, password });
    }
    let (destination, port, path) = if let Some(rest) = url.strip_prefix("ssh://") {
        let (host, path) = rest.split_once('/')?;
        match host.rsplit_once(':') {
            Some((h, p)) => (h, Some(p.to_string()), path),
            None => (host, None, path),
        }
    } else if url.contains("://") {
        return None;
    } else {
        // git@host:path, but not ./some:file
        let (host, path) = url.split_once(':')?;
        if host.contains('/') {
            return None;
        }
        (host, None, path)
    };
    let host = destination.rsplit('@').next()?;
    let https = format!("https://{host}/{}", path.trim_start_matches('/'));
    Some(Remote::Ssh { url: url.into(), destination: destination.into(), port, https })
}

/// Clones without credentials first: what is public doesn't need any.
pub fn anonymous_way(remote: &Remote) -> CloneWay {
    let url = match remote {
        Remote::Http { url, .. } => url,
        Remote::Ssh { https, .. } => https,
    };
    CloneWay { url: url.clone(), ..Default::default() }
}

/// Clones with the user's own credentials. `None` if there are none to be found without asking.
pub fn private_way(root: &Path, remote: &Remote) -> Option<CloneWay> {
    match remote {
        Remote::Http { url, user: Some(user), password: Some(password) } => Some(CloneWay {
            url: url.clone(),
            user: user.clone(),
            password: password.clone(),
            ..Default::default()
        }),
        Remote::Http { url, user, .. } => {
            let mut question = format!("url={url}\n");
            if let Some(user) = user {
                question += &format!("username={user}\n");
            }
            let mut c = command(root);
            c.args(["-c", "core.askPass=", "credential", "fill"])
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GCM_INTERACTIVE", "never")
                .env("GIT_ASKPASS", "")
                .env("SSH_ASKPASS", "");
            let answer = String::from_utf8(run(&mut c, question.as_bytes(), &[0]).ok()?).ok()?;
            let field = |name: &str| {
                answer
                    .lines()
                    .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
                    .map(String::from)
            };
            Some(CloneWay {
                url: url.clone(),
                user: field("username")?,
                password: field("password")?,
                ..Default::default()
            })
        }
        Remote::Ssh { url, destination, port, .. } => {
            std::env::var_os("SSH_AUTH_SOCK")?;
            let (ssh, known_hosts) = ssh_options(destination, port.as_deref())?;
            Some(CloneWay { url: url.clone(), ssh, known_hosts, ..Default::default() })
        }
    }
}

/// Resolves the user's SSH configuration, and finds the known keys of the git server. Without a
/// known key the machine couldn't tell whether it talks to the right server.
fn ssh_options(destination: &str, port: Option<&str>) -> Option<(String, String)> {
    let mut c = Command::new("ssh");
    c.arg("-G");
    if let Some(port) = port {
        c.args(["-p", port]);
    }
    let config = String::from_utf8(run(c.args(["--", destination]), b"", &[0]).ok()?).ok()?;
    let option = |name: &str| {
        config.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')).unwrap_or_default()
    };
    let (host, port, user) = (option("hostname"), option("port"), option("user"));
    let simple = |s: &str| {
        let ok = |c: char| c.is_ascii_alphanumeric() || "._-:".contains(c);
        !s.is_empty() && !s.starts_with('-') && s.chars().all(ok)
    };
    if ![host, port, user].into_iter().all(simple) {
        return None;
    }
    let name = match option("hostkeyalias") {
        "" if port == "22" => host.to_string(),
        "" => format!("[{host}]:{port}"),
        alias => alias.to_string(),
    };
    let home = std::env::var("HOME").unwrap_or_default();
    let files = [option("userknownhostsfile"), option("globalknownhostsfile")].join(" ");
    let mut known = String::new();
    for file in files.split_whitespace() {
        let file = file.strip_prefix("~/").map_or(file.to_string(), |f| format!("{home}/{f}"));
        let mut c = Command::new("ssh-keygen");
        let Ok(found) = run(c.args(["-F", &name, "-f", &file]), b"", &[0]) else { continue };
        for line in String::from_utf8_lossy(&found).lines() {
            if !line.starts_with(['#', '@'])
                && let Some((_, key)) = line.split_once(' ')
            {
                known += &format!("cloudlift-git {key}\n");
            }
        }
    }
    let options = format!("-o HostName={host} -o Port={port} -o User={user}");
    (!known.is_empty()).then_some((options, known))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn https_of(url: &str) -> Option<String> {
        parse_remote(url).map(|r| anonymous_way(&r).url)
    }

    #[test]
    fn remotes_are_recognized() {
        let expected = Some("https://example.com/me/repo.git".to_string());
        assert_eq!(https_of("git@example.com:me/repo.git"), expected);
        assert_eq!(https_of("ssh://git@example.com:2222/me/repo.git"), expected);
        assert_eq!(https_of("https://me:token@example.com/me/repo.git"), expected);
        assert_eq!(https_of("/srv/repo.git"), None);
        assert_eq!(https_of("./odd:name"), None);
        assert_eq!(https_of("file:///srv/repo.git"), None);
    }

    #[test]
    fn passwords_are_taken_out_of_addresses() {
        assert_eq!(public_url("https://me:token@example.com/r"), "https://example.com/r");
        assert_eq!(public_url("git@example.com:r"), "git@example.com:r");
        let remote = parse_remote("https://me:token@example.com/r").unwrap();
        let way = private_way(Path::new("."), &remote).unwrap();
        assert_eq!((way.user.as_str(), way.password.as_str()), ("me", "token"));
    }
}

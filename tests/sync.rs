//! Machine tests for the file sync, with real virtual machines. Like `machine.rs`, they only run
//! with `cargo test --test sync -- --ignored`.

mod support;

use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Command, Output},
};
use support::{
    FakeAws,
    git_server::{HOST, git},
    stderr,
};
use tempfile::TempDir;

const BUSYBOX: &str = "public.ecr.aws/docker/library/busybox:stable";
const GIT: &str = "alpine/git:v2.56.1";

fn folder(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), files);
    dir
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn read(dir: &Path, path: &str) -> String {
    fs::read_to_string(dir.join(path)).unwrap_or_else(|_| "(missing)".into())
}

fn cloudlift(aws: &FakeAws, dir: &Path, image: &str, options: &[&str], shell: &str) -> Command {
    let mut c = aws.cloudlift(&[&["run", "--image", image], options, &["--", shell]].concat());
    c.current_dir(dir);
    c
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
#[ignore = "needs KVM"]
fn a_plain_folder_goes_up_and_results_come_back() {
    let aws = FakeAws::with_vms();
    let dir = folder(&[
        (".gitignore", "*.log\nout/\n"),
        ("input file.txt", "in"),
        ("edit me", "old"),
        ("delete-me", "stays here"),
        ("secret.log", "ignored"),
        ("out/needed", "needed"),
    ]);
    let options = [
        "--upload",
        "out/needed",
        "--download",
        "out/app",
        "--upload",
        "typo1",
        "--download",
        "typo2",
    ];
    let shell = "echo started; find . -type f | sort; cat 'input file.txt' out/needed; sleep 6; \
        echo new > 'new file'; echo job > 'edit me'; echo x > build.log; echo app > out/app; \
        echo changed > out/needed; rm delete-me; mkdir -p deep/er; echo d > deep/er/file; exit 4";
    let mut child = cloudlift(&aws, dir.path(), BUSYBOX, &options, shell).spawn().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    output.read_line(&mut first).unwrap();
    fs::write(dir.path().join("edit me"), "mine").unwrap();
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut output, &mut rest).unwrap();
    let out = child.wait_with_output().unwrap();
    let log = stderr(&out);

    assert_eq!(out.status.code(), Some(4), "{log}");
    let uploaded = "./.gitignore\n./delete-me\n./edit me\n./input file.txt\n./out/needed\ninneeded";
    assert_eq!(rest, uploaded, "{log}");
    assert_eq!(read(dir.path(), "new file"), "new\n");
    assert_eq!(read(dir.path(), "deep/er/file"), "d\n");
    assert_eq!(read(dir.path(), "out/app"), "app\n");
    // Ignored, so only --download brings them back.
    assert_eq!(read(dir.path(), "build.log"), "(missing)");
    assert_eq!(read(dir.path(), "out/needed"), "needed");
    assert_eq!(read(dir.path(), "delete-me"), "stays here");
    assert_eq!(read(dir.path(), "edit me"), "mine");
    assert_eq!(read(dir.path(), "edit me.cloudlift"), "job\n");
    assert!(log.contains("edit me changed here too"), "{log}");
    assert!(log.contains("--upload typo1 matches nothing"), "{log}");
    assert!(log.contains("--download typo2 matches no changed file"), "{log}");
    aws.assert_nothing_left();
}

#[test]
#[ignore = "needs KVM"]
fn a_timeout_still_brings_partial_results() {
    let aws = FakeAws::with_vms();
    let dir = folder(&[("a", "")]);
    let shell = "echo half > partial; sleep 1000";
    let out = cloudlift(&aws, dir.path(), BUSYBOX, &["--timeout", "90s"], shell).output().unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", stderr(&out));
    assert_eq!(read(dir.path(), "partial"), "half\n", "{}", stderr(&out));
    aws.assert_nothing_left();
}

/// A bare repo with one commit, and a clone with every kind of local change.
fn repo_with_changes(url: &str) -> (TempDir, TempDir) {
    let (bare, dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    git(bare.path(), &["init", "-q", "--bare"]);
    let d = dir.path();
    git(d, &["init", "-q"]);
    write(
        d,
        &[
            ("kept", "1"),
            ("changed", "1"),
            ("deleted", "1"),
            ("sub/deleted", "1"),
            (".gitignore", "*.log\n"),
        ],
    );
    git(d, &["add", "."]);
    git(d, &["commit", "-qm", "pushed"]);
    git(d, &["tag", "v1"]);
    git(d, &["push", "-q", bare.path().to_str().unwrap(), "main", "v1"]);
    git(d, &["remote", "add", "origin", url]);
    git(d, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(d, &["checkout", "-qb", "feature"]);
    write(d, &[("committed", "2")]);
    git(d, &["add", "."]);
    git(d, &["commit", "-qm", "not pushed"]);
    write(d, &[("changed", "3"), ("untracked", "3"), ("x.log", "ignored")]);
    fs::remove_file(d.join("deleted")).unwrap();
    fs::remove_dir_all(d.join("sub")).unwrap();
    (bare, dir)
}

/// Prints everything that makes up the state of a repo.
const INSPECT: &str = "git status --short --branch; git log --all --format='%H %D %s'; \
    git ls-files --others; cat changed committed untracked; ls";

/// The machine must have the same repo as the local folder.
fn assert_same_repo(dir: &Path, out: &Output) {
    let mut local = Command::new("sh");
    local
        .arg("-c")
        .arg(INSPECT)
        .current_dir(dir)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    let local = stdout(&local.output().unwrap());
    // An ignored file isn't uploaded.
    assert_eq!(out.status.code(), Some(0), "{}", stderr(out));
    assert_eq!(stdout(out), local.replace("x.log\n", ""), "{}", stderr(out));
    assert!(local.contains("not pushed"));
}

#[test]
#[ignore = "needs KVM"]
fn a_private_repo_is_cloned_with_the_users_token() {
    let aws = FakeAws::with_vms();
    let (bare, dir) = repo_with_changes("replaced below");
    let url = aws.serve_repo(bare.path(), Some("s3cret-token"));
    git(dir.path(), &["remote", "set-url", "origin", &url]);
    let helper = "!f() { echo username=me; echo password=s3cret-token; }; f";
    git(dir.path(), &["config", "credential.helper", helper]);
    let out = cloudlift(&aws, dir.path(), GIT, &[], INSPECT).output().unwrap();
    assert!(stderr(&out).contains("cloned the repo from its remote"), "{}", stderr(&out));
    assert_same_repo(dir.path(), &out);
    let requests = aws.repo_requests();
    assert!(!requests[0] && requests.contains(&true), "without a password first: {requests:?}");

    // The job controls the whole machine, and still must not find the token anywhere on its disk.
    let search = "docker run --rm --privileged -v /:/host:ro busybox sh -c \
        'find /host/var /host/etc /host/root /host/home -xdev -type f -exec grep -l s3cret\"\"-token {} + 2>/dev/null; echo done'";
    let out = cloudlift(&aws, dir.path(), "docker:cli", &[], search).output().unwrap();
    assert_eq!(stdout(&out), "done\n", "{}", stderr(&out));
    aws.assert_nothing_left();
}

#[test]
#[ignore = "needs KVM"]
fn a_private_repo_is_cloned_with_the_users_ssh_agent() {
    let aws = FakeAws::with_vms();
    let (bare, dir) = repo_with_changes("replaced below");
    let server = aws.ssh_server(bare.path().into());
    let url = format!("ssh://git@{HOST}:{}/repo.git", server.port);
    git(dir.path(), &["remote", "set-url", "origin", &url]);
    let path = format!("{}:{}", server.ssh_folder().display(), std::env::var("PATH").unwrap());
    // The job must not reach the agent.
    let shell = format!("{INSPECT}; [ -z \"$SSH_AUTH_SOCK\" ]");
    let out = cloudlift(&aws, dir.path(), GIT, &[], &shell)
        .env("PATH", path)
        .env("SSH_AUTH_SOCK", &server.agent_socket)
        .output()
        .unwrap();
    assert!(stderr(&out).contains("cloned the repo from its remote"), "{}", stderr(&out));
    assert_same_repo(dir.path(), &out);
    aws.assert_nothing_left();
}

#[test]
#[ignore = "needs KVM"]
fn a_repo_that_cannot_be_cloned_is_uploaded_and_runs_in_its_subfolder() {
    let aws = FakeAws::with_vms();
    let (_bare, dir) = repo_with_changes(&format!("http://{HOST}:1/unreachable.git"));
    write(dir.path(), &[("tool/file", "4")]);
    let shell = format!(
        "pwd >&2; cd ..; {INSPECT}; echo r > tool/result; git commit -qam job 2>&1 | head -0"
    );
    let before = git(dir.path(), &["rev-parse", "HEAD"]);
    let local = dir.path().join("tool");
    let out = cloudlift(&aws, &local, GIT, &[], &shell).output().unwrap();
    assert!(stderr(&out).contains("uploading it with its history"), "{}", stderr(&out));
    assert!(stderr(&out).contains("\n/work/tool\n"), "{}", stderr(&out));
    assert_eq!(read(dir.path(), "tool/result"), "r\n");
    fs::remove_file(dir.path().join("tool/result")).unwrap();
    assert_same_repo(dir.path(), &out);
    // The job's own commits stay on the machine.
    assert_eq!(git(dir.path(), &["rev-parse", "HEAD"]), before);
    aws.assert_nothing_left();
}

/// A folder with a gitignored file `big` that doesn't compress. 30 MB are enough to fill the
/// SSH library's queue if nobody reads from the connection during the upload.
fn folder_with_big_file() -> TempDir {
    let dir = folder(&[(".gitignore", "big\n")]);
    let mut big = vec![0; 30_000_000];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut big);
    fs::write(dir.path().join("big"), big).unwrap();
    dir
}

#[test]
#[ignore = "needs KVM"]
fn a_large_upload_arrives_complete() {
    let aws = FakeAws::with_vms();
    let dir = folder_with_big_file();
    let local = Command::new("sha256sum").arg("big").current_dir(dir.path()).output().unwrap();
    let options = ["--upload", "big", "--timeout", "120s"];
    let out = cloudlift(&aws, dir.path(), BUSYBOX, &options, "sha256sum big").output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), stdout(&local), "{}", stderr(&out));
    aws.assert_nothing_left();
}

#[test]
#[ignore = "needs KVM"]
fn a_failure_on_the_machine_ends_the_upload() {
    let aws = FakeAws::with_vms();
    aws.fail_unpacking();
    let dir = folder_with_big_file();
    let options = ["--upload", "big", "--timeout", "120s"];
    let out = cloudlift(&aws, dir.path(), BUSYBOX, &options, "true").output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", stderr(&out));
    assert!(stderr(&out).contains("unpacking failed"), "{}", stderr(&out));
    aws.assert_nothing_left();
}

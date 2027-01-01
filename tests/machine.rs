//! Machine tests: cloudlift against real virtual machines. They need KVM and some minutes, so
//! they only run with `cargo test --test machine -- --ignored`.

mod support;

use std::{
    io::{BufRead, BufReader},
    process::{Child, Command},
    time::{Duration, Instant},
};
use support::{FakeAws, signal, stderr};

const IMAGE: &str = "public.ecr.aws/docker/library/busybox:stable";

/// `cloudlift run` with short countdowns.
fn cloudlift(aws: &FakeAws, options: &[&str], shell: &str) -> Command {
    let args = [&["run", "--image", IMAGE], options, &["--", shell]].concat();
    let mut c = aws.cloudlift(&args);
    c.env("CLOUDLIFT_TEST_COUNTDOWN", "20").env("CLOUDLIFT_TEST_RESET_INTERVAL", "4");
    c
}

/// Waits for the job's first line of output.
fn wait_for_output(child: &mut Child) -> impl BufRead + use<> {
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "started\n");
    reader
}

#[test]
#[ignore = "needs KVM"]
fn a_job_runs_as_if_it_were_local() {
    let aws = FakeAws::with_vms();
    let shell = "echo out; echo \"$A-$B\" >&2; pwd; tail /dev/zero; echo \"survived $?\"; exit 7";
    let out =
        cloudlift(&aws, &["--env", "A=x y", "--env", "B"], shell).env("B", "z'z").output().unwrap();
    assert_eq!(out.status.code(), Some(7), "{}", stderr(&out));
    // `tail /dev/zero` takes all memory: it is killed, the machine isn't affected.
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "out\n/work\nsurvived 137\n",
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("x y-z'z\n"));
    assert!(stderr(&out).contains("image: public.ecr.aws/docker/library/busybox@sha256:"));
    aws.assert_nothing_left();
}

#[test]
#[ignore = "needs KVM"]
fn the_machine_deletes_itself_if_cloudlift_dies() {
    let aws = FakeAws::with_vms();
    let mut child = cloudlift(&aws, &[], "echo started; sleep 1000").spawn().unwrap();
    let _output = wait_for_output(&mut child);
    std::thread::sleep(Duration::from_secs(5)); // At least one reset.
    child.kill().unwrap();
    child.wait().unwrap();
    let start = Instant::now();
    assert_eq!(aws.live_machines().len(), 1);
    aws.wait_for("the watchdog", 30, || aws.live_machines().is_empty());
    assert!(start.elapsed() > Duration::from_secs(10), "the watchdog ran out too early");
    assert!(aws.requests("TerminateInstances").is_empty());
    aws.with_vm(|vm| vm.assert_gone());
}

#[test]
#[ignore = "needs KVM"]
fn the_machine_deletes_itself_if_cloudlift_never_connects() {
    let aws = FakeAws::with_vms();
    let mut c = cloudlift(&aws, &[], "true");
    let mut child = c.env("CLOUDLIFT_TEST_STARTUP_COUNTDOWN", "15").spawn().unwrap();
    aws.wait_for("the launch", 20, || !aws.live_machines().is_empty());
    child.kill().unwrap();
    child.wait().unwrap();
    aws.wait_for("the watchdog", 80, || aws.live_machines().is_empty());
    assert!(aws.requests("TerminateInstances").is_empty());
    aws.with_vm(|vm| vm.assert_gone());
}

#[test]
#[ignore = "needs KVM"]
fn a_frozen_machine_is_deleted() {
    let aws = FakeAws::with_vms();
    let mut child = cloudlift(&aws, &[], "echo started; sleep 1000").spawn().unwrap();
    let _output = wait_for_output(&mut child);
    aws.with_vm(|vm| vm.freeze());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", stderr(&out));
    assert!(stderr(&out).contains("hasn't answered for 20s"), "{}", stderr(&out));
    aws.assert_nothing_left();
}

/// The first contact falls between two of the regular watchdog resets, and the machine freezes
/// before the next one. The normal countdown must apply already, not the longer startup countdown.
#[test]
#[ignore = "needs KVM"]
fn a_machine_that_freezes_right_after_the_first_contact_is_deleted() {
    let aws = FakeAws::with_vms();
    aws.hide_addresses(true);
    let mut c = cloudlift(&aws, &[], "echo started; sleep 1000");
    // Resets are tried for 20s from the launch, then there is a pause until 40s.
    c.env("CLOUDLIFT_TEST_RESET_INTERVAL", "20")
        .env("CLOUDLIFT_TEST_COUNTDOWN", "30")
        .env("CLOUDLIFT_TEST_STARTUP_COUNTDOWN", "90");
    let mut child = c.spawn().unwrap();
    aws.wait_for("the launch", 20, || !aws.live_machines().is_empty());
    std::thread::sleep(Duration::from_secs(22));
    aws.hide_addresses(false);
    let _output = wait_for_output(&mut child);
    aws.with_vm(|vm| vm.freeze());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(125), "{}", stderr(&out));
    assert!(stderr(&out).contains("hasn't answered for 30s"), "{}", stderr(&out));
    aws.assert_nothing_left();
}

#[test]
#[ignore = "needs KVM"]
fn a_short_dropout_loses_no_output() {
    let aws = FakeAws::with_vms();
    let shell = "echo started; for i in $(seq 1 25); do echo $i; sleep 1; done; exit 3";
    let mut child = cloudlift(&aws, &[], shell).spawn().unwrap();
    let mut output = wait_for_output(&mut child);
    std::thread::sleep(Duration::from_secs(3));
    aws.change_public_ip("203.0.113.2");
    aws.with_vm(|vm| vm.freeze());
    std::thread::sleep(Duration::from_secs(9));
    aws.with_vm(|vm| vm.resume());
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut output, &mut rest).unwrap();
    let out = child.wait_with_output().unwrap();
    let expected: String = (1..=25).map(|i| format!("{i}\n")).collect();
    assert_eq!(rest, expected, "{}", stderr(&out));
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(stderr(&out).contains("reconnected"), "{}", stderr(&out));
    assert!(stderr(&out).contains("firewall updated"), "{}", stderr(&out));
    let revoked = aws.requests("RevokeSecurityGroupIngress");
    assert_eq!(revoked[0].1["CidrIp"], "203.0.113.1/32");
    aws.assert_nothing_left();
}

#[test]
#[ignore = "needs KVM"]
fn a_running_job_stops_at_the_timeout_and_on_ctrl_c() {
    let aws = FakeAws::with_vms();
    let out = cloudlift(&aws, &["--timeout", "90s"], "echo started; sleep 1000").output().unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", stderr(&out));
    assert_eq!(out.stdout, b"started\n", "{}", stderr(&out));
    aws.assert_nothing_left();

    let mut child = cloudlift(&aws, &[], "echo started; sleep 1000").spawn().unwrap();
    let _output = wait_for_output(&mut child);
    signal(&child, "-INT");
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    aws.assert_nothing_left();
}

#[test]
#[ignore = "needs KVM"]
fn a_command_that_does_not_exist_fails_as_in_a_shell() {
    let aws = FakeAws::with_vms();
    let out = aws.run(&["run", "--image", IMAGE, "--", "no-such-command"]);
    assert_eq!(out.status.code(), Some(127), "{}", stderr(&out));
    assert!(stderr(&out).contains("no-such-command"), "{}", stderr(&out));
    aws.assert_nothing_left();
}

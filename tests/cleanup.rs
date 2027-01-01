//! Fast tests: no machine may be left over, whatever goes wrong. Nothing answers on SSH here.

mod support;

use std::time::{Duration, SystemTime, UNIX_EPOCH};
use support::{FakeAws, price, signal, stderr};

fn one_machine() -> FakeAws {
    FakeAws::start(&[price("eu-north-1", "c5a.large", 2, 4, "0.0105")])
}

#[test]
fn a_timeout_deletes_the_machine() {
    let aws = one_machine();
    let out = aws.run(&["run", "--timeout", "2s", "--", "true"]);
    assert_eq!(out.status.code(), Some(124), "{}", stderr(&out));
    assert!(stderr(&out).contains("timeout of 2s reached"));
    assert!(stderr(&out).contains("c5a.large for"), "price summary: {}", stderr(&out));
    assert_eq!(aws.requests("RunInstances").len(), 1);
    aws.assert_nothing_left();
}

#[test]
fn stop_signals_delete_the_machine() {
    for (name, code) in [("-INT", 130), ("-TERM", 143), ("-HUP", 129)] {
        let aws = one_machine();
        let child = aws.cloudlift(&["run", "--", "true"]).spawn().unwrap();
        aws.wait_for("the launch", 10, || !aws.live_machines().is_empty());
        signal(&child, name);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{}", stderr(&out));
        aws.assert_nothing_left();
    }
}

#[test]
fn ctrl_c_during_the_launch_request_deletes_the_machine() {
    let aws = one_machine();
    aws.slow_launch(3);
    let child = aws.cloudlift(&["run", "--", "true"]).spawn().unwrap();
    aws.wait_for("the launch request", 10, || !aws.live_machines().is_empty());
    signal(&child, "-INT");
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    aws.assert_nothing_left();
}

#[test]
fn a_machine_whose_launch_answer_got_lost_is_deleted() {
    let aws = one_machine();
    aws.lose_launch_answer();
    let out = aws.run(&["run", "--", "true"]);
    assert_eq!(out.status.code(), Some(125), "{}", stderr(&out));
    assert_eq!(aws.requests("RunInstances").len(), 1);
    aws.assert_nothing_left();
}

#[test]
fn deleting_is_repeated_until_it_works() {
    let aws = one_machine();
    aws.fail_terminates(2);
    let out = aws.run(&["run", "--timeout", "1s", "--", "true"]);
    assert_eq!(out.status.code(), Some(124), "{}", stderr(&out));
    assert!(stderr(&out).contains("trying again"), "{}", stderr(&out));
    assert_eq!(aws.requests("TerminateInstances").len(), 3);
    aws.assert_nothing_left();
}

#[test]
fn a_closed_terminal_does_not_prevent_deleting() {
    let aws = one_machine();
    let mut child = aws.cloudlift(&["run", "--timeout", "3s", "--", "true"]).spawn().unwrap();
    drop(child.stderr.take());
    drop(child.stdout.take());
    child.wait().unwrap();
    assert_eq!(aws.requests("RunInstances").len(), 1);
    aws.assert_nothing_left();
}

#[test]
fn the_next_run_deletes_only_expired_machines_of_cloudlift() {
    let aws = one_machine();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let past = (now - Duration::from_secs(60)).as_secs().to_string();
    let future = (now + Duration::from_secs(600)).as_secs().to_string();
    let expired = aws.old_machine("eu-west-3", Some(("cloudlift", &past)));
    let mut keep = vec![
        aws.old_machine("eu-west-3", Some(("cloudlift", &future))),
        aws.old_machine("eu-west-1", None),
        aws.old_machine("eu-west-1", Some(("other", &past))),
    ];
    let out = aws.run(&["run", "--timeout", "1s", "--", "true"]);
    assert!(stderr(&out).contains(&format!("deleted old machine {expired}")), "{}", stderr(&out));
    let mut live = aws.live_machines();
    live.sort();
    keep.sort();
    assert_eq!(live, keep);
}

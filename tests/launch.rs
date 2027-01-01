//! Fast tests: which machine is launched, and how.

mod support;

use base64::{Engine, prelude::BASE64_STANDARD};
use std::process::Output;
use support::{FakeAws, price, stderr};

fn launched_types(aws: &FakeAws) -> Vec<String> {
    aws.requests("RunInstances").iter().map(|(_, p)| p["InstanceType"].clone()).collect()
}

const SHORT: [&str; 5] = ["run", "--timeout", "1s", "--", "true"];

#[test]
fn the_cheapest_matching_machine_in_all_regions_is_used() {
    let aws = FakeAws::start(&[
        price("eu-north-1", "c5.large", 2, 4, "0.03"),
        price("eu-west-3", "m5.large", 2, 8, "0.02"),
        price("eu-west-3", "c7i-flex.large", 2, 4, "0.001"),
        price("eu-west-1", "c5.small", 1, 4, "0.001"),
        price("eu-west-1", "c1.medium", 2, 1, "0.001"),
    ]);
    let out = aws.run(&SHORT);
    assert!(
        stderr(&out).contains("launched m5.large in eu-west-3a for $0.0200"),
        "{}",
        stderr(&out)
    );
    assert_eq!(launched_types(&aws), ["m5.large"]);
    aws.assert_nothing_left();
}

#[test]
fn without_capacity_the_next_cheapest_is_tried() {
    let aws = FakeAws::start(&[
        price("eu-north-1", "c5a.large", 2, 4, "0.01"),
        price("eu-north-1", "m5.large", 2, 8, "0.02"),
    ]);
    aws.no_capacity("c5a.large");
    let out = aws.run(&SHORT);
    assert!(stderr(&out).contains("no capacity for c5a.large"), "{}", stderr(&out));
    assert_eq!(launched_types(&aws), ["c5a.large", "m5.large"]);
    aws.assert_nothing_left();
}

#[test]
fn without_any_capacity_cloudlift_fails() {
    let aws = FakeAws::start(&[price("eu-north-1", "c5a.large", 2, 4, "0.01")]);
    aws.no_capacity("c5a.large");
    let out = aws.run(&SHORT);
    assert_eq!(out.status.code(), Some(125));
    assert!(stderr(&out).contains("no spot machine is available"), "{}", stderr(&out));
    aws.assert_nothing_left();
}

#[test]
fn an_exact_type_can_be_chosen() {
    let aws = FakeAws::start(&[
        price("eu-north-1", "c5a.large", 2, 4, "0.01"),
        price("eu-north-1", "m5.large", 2, 8, "0.02"),
    ]);
    // The fake doesn't filter by name, unlike AWS, so check the request.
    aws.run(&["run", "--instance", "m5.large", "--timeout", "1s", "--", "true"]);
    let (_, p) = &aws.requests("DescribeInstanceTypes")[0];
    assert!(p.values().any(|v| v == "m5.large"));
    let out = aws.run(&["run", "--instance", "m5.large", "--vcpu", "4", "--", "true"]);
    assert_eq!(out.status.code(), Some(2));
    aws.assert_nothing_left();
}

#[test]
fn a_region_that_denies_access_is_skipped_with_a_warning() {
    let aws = FakeAws::start(&[
        price("eu-north-1", "c5a.large", 2, 4, "0.01"),
        price("eu-west-3", "m5.large", 2, 8, "0.02"),
    ]);
    aws.deny("eu-north-1");
    let out = aws.run(&SHORT);
    assert!(stderr(&out).contains("warning: skipping eu-north-1"), "{}", stderr(&out));
    assert!(!stderr(&out).contains("trying again"), "{}", stderr(&out));
    assert_eq!(launched_types(&aws), ["m5.large"]);
    aws.assert_nothing_left();
}

/// How often the AWS library itself sends a request.
const LIBRARY_ATTEMPTS: u32 = 3;

fn price_lookups(aws: &FakeAws, region: &str) -> usize {
    aws.requests("DescribeSpotPriceHistory").iter().filter(|(r, _)| r == region).count()
}

#[test]
fn a_region_that_gives_no_answer_is_asked_again() {
    let aws = FakeAws::start(&[
        price("eu-north-1", "c5a.large", 2, 4, "0.01"),
        price("eu-west-3", "m5.large", 2, 8, "0.02"),
    ]);
    aws.leave_prices_unanswered("eu-north-1", LIBRARY_ATTEMPTS);
    let out = aws.run(&SHORT);
    assert!(stderr(&out).contains("couldn't reach eu-north-1, trying again"), "{}", stderr(&out));
    assert!(!stderr(&out).contains("skipping"), "{}", stderr(&out));
    assert_eq!(launched_types(&aws), ["c5a.large"]);
    aws.assert_nothing_left();
}

#[test]
fn a_region_that_never_answers_is_skipped_with_a_warning() {
    let aws = FakeAws::start(&[
        price("eu-north-1", "c5a.large", 2, 4, "0.01"),
        price("eu-west-3", "m5.large", 2, 8, "0.02"),
    ]);
    aws.leave_prices_unanswered("eu-north-1", u32::MAX);
    let out = aws.run(&SHORT);
    assert!(stderr(&out).contains("warning: skipping eu-north-1"), "{}", stderr(&out));
    assert_eq!(price_lookups(&aws, "eu-north-1"), 2 * LIBRARY_ATTEMPTS as usize);
    assert_eq!(launched_types(&aws), ["m5.large"]);
    aws.assert_nothing_left();
}

#[test]
fn a_missing_variable_stops_before_anything_is_launched() {
    let aws = FakeAws::start(&[price("eu-north-1", "c5a.large", 2, 4, "0.01")]);
    let out = aws.run(&["run", "--env", "CLOUDLIFT_NOT_SET", "--", "true"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("CLOUDLIFT_NOT_SET"));
    assert!(aws.requests("RunInstances").is_empty());
    aws.assert_nothing_left();
}

#[test]
fn the_launch_request_contains_every_safeguard() {
    let aws = FakeAws::start(&[price("eu-north-1", "c5a.large", 2, 4, "0.01")]);
    let args = ["run", "--env", "TOKEN=very-secret", "--timeout", "1s", "--", "true"];
    let out = aws.run(&args);
    let requests = aws.requests("RunInstances");
    let (_, p) = &requests[0];
    assert_eq!(p["InstanceInitiatedShutdownBehavior"], "terminate");
    assert_eq!(p["InstanceMarketOptions.MarketType"], "spot");
    assert_eq!(p["BlockDeviceMapping.1.Ebs.DeleteOnTermination"], "true");
    assert_eq!(p["MetadataOptions.HttpPutResponseHopLimit"], "1");
    assert!(p.iter().any(|(k, v)| k.ends_with(".Key") && v == "cloudlift"));
    assert!(!p.keys().any(|k| k.contains("IamInstanceProfile")));
    let user_data = String::from_utf8(BASE64_STANDARD.decode(&p["UserData"]).unwrap()).unwrap();
    assert!(user_data.contains("--on-active=600"), "{user_data}");
    assert!(!user_data.contains("_KEY@"));
    assert!(!user_data.contains("very-secret"));
    assert!(!stderr(&out).contains("very-secret"));

    let firewall = aws.requests("AuthorizeSecurityGroupIngress");
    assert_eq!(firewall.len(), 1);
    let (_, rule) = &firewall[0];
    assert_eq!((rule["CidrIp"].as_str(), rule["FromPort"].as_str()), ("203.0.113.1/32", "22"));
    aws.assert_nothing_left();
}

/// Runs cloudlift without credentials in the environment, but with this AWS credentials file.
fn run_with_credentials_file(aws: &FakeAws, content: &str, profile: Option<&str>) -> Output {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), content).unwrap();
    let mut c = aws.cloudlift(&SHORT);
    c.env_remove("AWS_ACCESS_KEY_ID")
        .env_remove("AWS_SECRET_ACCESS_KEY")
        .env_remove("AWS_SESSION_TOKEN")
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("AWS_SHARED_CREDENTIALS_FILE", file.path());
    if let Some(profile) = profile {
        c.env("AWS_PROFILE", profile);
    }
    c.output().unwrap()
}

#[test]
fn missing_credentials_are_reported_once() {
    let aws = FakeAws::start(&[price("eu-north-1", "c5a.large", 2, 4, "0.01")]);
    let out = run_with_credentials_file(&aws, "", None);
    assert_eq!(out.status.code(), Some(125));
    let text = stderr(&out);
    assert!(text.starts_with("cloudlift: error: no AWS credentials found."), "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");
    aws.assert_nothing_left();
}

#[test]
fn the_cloudlift_profile_is_used_unless_another_one_is_chosen() {
    let aws = FakeAws::start(&[price("eu-north-1", "c5a.large", 2, 4, "0.01")]);
    let keys = "aws_access_key_id = test\naws_secret_access_key = test\n";
    // The other profile can't work, so the exit shows which one was used.
    let broken = "role_arn = arn:aws:iam::000000000000:role/x\nsource_profile = missing\n";

    let own = format!("[default]\n{broken}[cloudlift]\n{keys}");
    let out = run_with_credentials_file(&aws, &own, None);
    assert!(stderr(&out).contains("launched c5a.large"), "{}", stderr(&out));

    let out = run_with_credentials_file(&aws, &own, Some("default"));
    assert_eq!(out.status.code(), Some(125));
    let text = stderr(&out);
    assert!(text.contains("couldn't load the AWS credentials"), "{text}");
    assert_eq!(text.lines().count(), 1, "{text}");

    let out = run_with_credentials_file(&aws, &format!("[default]\n{keys}"), None);
    assert!(stderr(&out).contains("launched c5a.large"), "{}", stderr(&out));

    // Keys in the environment also go first.
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), format!("[cloudlift]\n{broken}")).unwrap();
    let mut c = aws.cloudlift(&SHORT);
    let out = c.env("AWS_SHARED_CREDENTIALS_FILE", file.path()).output().unwrap();
    assert!(stderr(&out).contains("launched c5a.large"), "{}", stderr(&out));
    aws.assert_nothing_left();
}

//! Fast tests: which machine is launched, and how.

mod support;

use base64::{Engine, prelude::BASE64_STANDARD};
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

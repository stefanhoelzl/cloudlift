//! Everything that talks to AWS.

use crate::{
    cli::{Arch, RunArgs},
    say,
    settings::REGIONS,
};
use anyhow::{Context, Result, anyhow, bail};
use aws_credential_types::provider::{ProvideCredentials, error::CredentialsError};
use aws_sdk_ec2::{
    Client,
    error::{DisplayErrorContext, ProvideErrorMetadata, SdkError},
    primitives::DateTime,
    types::{
        ArchitectureType, BlockDeviceMapping, EbsBlockDevice, Filter, HttpTokensState,
        InstanceInterruptionBehavior, InstanceMarketOptionsRequest, InstanceMetadataOptionsRequest,
        InstanceNetworkInterfaceSpecification, InstanceStateName, InstanceType, MarketType,
        ResourceType, ShutdownBehavior, SpotInstanceType, SpotMarketOptions, Tag, TagSpecification,
        VolumeType,
    },
};
use aws_types::os_shim_internal::{Env, Fs};
use futures::future::join_all;
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::task::JoinSet;

/// Marks everything cloudlift creates. The value is the deadline, or `network` for the network.
const TAG: &str = "cloudlift";
/// The job that a machine or firewall group belongs to.
const JOB_TAG: &str = "cloudlift-job";
/// The AWS profile that is used if it exists and the user chose nothing else.
const PROFILE: &str = "cloudlift";

/// A machine that could be launched.
#[derive(Clone, Debug)]
pub struct Offer {
    pub region: &'static str,
    pub zone: String,
    pub instance_type: String,
    pub arch: Arch,
    pub price: f64,
}

pub enum LaunchError {
    /// Another offer may work.
    NoCapacity(String),
    /// No other offer in this region will work.
    RegionFull(String),
    Other(anyhow::Error),
}

/// AWS gave no answer, so asking again can help.
#[derive(Debug)]
struct Unreachable(String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unreachable {}

impl<E: Into<anyhow::Error>> From<E> for LaunchError {
    fn from(e: E) -> Self {
        LaunchError::Other(e.into())
    }
}

pub struct Launch<'a> {
    pub job: &'a str,
    pub offer: &'a Offer,
    pub disk: u32,
    pub deadline: SystemTime,
    pub user_data: String,
    pub my_ip: &'a str,
}

pub struct Launched {
    pub id: String,
    pub group: String,
}

pub struct Aws {
    clients: BTreeMap<&'static str, Client>,
}

/// An AWS error as one readable line.
fn explain<E, R>(e: SdkError<E, R>) -> anyhow::Error
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
    R: std::fmt::Debug + Send + Sync + 'static,
{
    match (e.code(), e.message()) {
        (Some(code), Some(message)) => anyhow!("{code}: {message}"),
        _ if matches!(e, SdkError::DispatchFailure(_) | SdkError::TimeoutError(_)) => {
            Unreachable(DisplayErrorContext(e).to_string()).into()
        }
        _ => anyhow!("{}", DisplayErrorContext(e)),
    }
}

fn filter(name: &str, value: impl Into<String>) -> Filter {
    Filter::builder().name(name).values(value).build()
}

fn tags(kind: ResourceType, tags: &[(&str, &str)]) -> TagSpecification {
    let tags = tags.iter().map(|(k, v)| Tag::builder().key(*k).value(*v).build());
    TagSpecification::builder().resource_type(kind).set_tags(Some(tags.collect())).build()
}

fn network_tags(kind: ResourceType) -> TagSpecification {
    tags(kind, &[(TAG, "network"), ("Name", "cloudlift")])
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn is_expired(tags: &[Tag], now: u64) -> bool {
    let value = tags.iter().find(|t| t.key() == Some(TAG)).and_then(Tag::value);
    value.and_then(|v| v.parse::<u64>().ok()).is_some_and(|deadline| deadline < now)
}

/// Whether to use the profile `cloudlift`. What the user sets in the environment goes first.
async fn use_own_profile() -> bool {
    let is_set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    if is_set("AWS_PROFILE") || is_set("AWS_ACCESS_KEY_ID") {
        return false;
    }
    // A broken file is reported when the credentials are loaded.
    aws_config::profile::load(&Fs::real(), &Env::real(), &Default::default(), None)
        .await
        .is_ok_and(|profiles| profiles.get_profile(PROFILE).is_some())
}

async fn check_credentials(config: &aws_config::SdkConfig) -> Result<()> {
    let provider = config.credentials_provider().context("no AWS credentials found")?;
    match provider.provide_credentials().await {
        Ok(_) => Ok(()),
        Err(CredentialsError::CredentialsNotLoaded(_)) => bail!(
            "no AWS credentials found. Create the AWS profile '{PROFILE}' with 'aws configure \
             --profile {PROFILE}', or choose another one with AWS_PROFILE"
        ),
        Err(e) => Err(anyhow::Error::new(e).context("couldn't load the AWS credentials")),
    }
}

impl Aws {
    /// Fails if there are no usable credentials, so that this is reported once and not by every
    /// request.
    pub async fn connect() -> Result<Self> {
        let mut loader = aws_config::from_env();
        if use_own_profile().await {
            loader = loader.profile_name(PROFILE);
        }
        let config = loader.load().await;
        check_credentials(&config).await?;
        let clients = REGIONS.iter().map(|region| {
            let c = aws_sdk_ec2::config::Builder::from(&config)
                .region(aws_sdk_ec2::config::Region::new(*region))
                .build();
            (*region, Client::from_conf(c))
        });
        Ok(Aws { clients: clients.collect() })
    }

    fn client(&self, region: &str) -> &Client {
        &self.clients[region]
    }

    /// All matching machines in all usable regions, cheapest first.
    pub async fn offers(&self, args: &RunArgs) -> Result<Vec<Offer>> {
        // Downloading all machine types takes long, and much larger ones are hardly ever the
        // cheapest. So they are only considered if nothing else fits.
        let offers = self.offers_up_to(args, Some(args.vcpu.saturating_mul(4))).await?;
        if !offers.is_empty() {
            return Ok(offers);
        }
        let offers = self.offers_up_to(args, None).await?;
        if offers.is_empty() {
            bail!("no spot machine matches these requirements");
        }
        Ok(offers)
    }

    async fn offers_up_to(&self, args: &RunArgs, vcpus: Option<u32>) -> Result<Vec<Offer>> {
        // A task for each region, so that a large answer from one doesn't hold up the others.
        let mut lookups = JoinSet::new();
        for (&region, client) in &self.clients {
            let (client, args) = (client.clone(), args.clone());
            lookups.spawn(async move {
                let mut result = region_offers(region, &client, &args, vcpus).await;
                // A skipped region can make the job much more expensive.
                if result.as_ref().is_err_and(|e| e.is::<Unreachable>()) {
                    say!("couldn't reach {region}, trying again");
                    result = region_offers(region, &client, &args, vcpus).await;
                }
                (region, result)
            });
        }
        let mut offers = Vec::new();
        let mut errors = Vec::new();
        while let Some(lookup) = lookups.join_next().await {
            let (region, result) = lookup?;
            match result {
                Ok(found) => offers.extend(found),
                Err(e) => errors.push((region, e)),
            }
        }
        if errors.len() == self.clients.len() {
            let (region, e) = errors.remove(0);
            return Err(e.context(format!("no AWS region is usable; {region} says")));
        }
        for (region, e) in errors {
            // A region that isn't enabled in the account answers with one of these.
            let text = format!("{e:#}");
            if !text.starts_with("AuthFailure") && !text.starts_with("OptInRequired") {
                say!("warning: skipping {region}: {text}");
            }
        }
        offers.sort_by(|a, b| a.price.total_cmp(&b.price).then(a.region.cmp(b.region)));
        Ok(offers)
    }

    /// Creates the job's firewall group and launches the machine with a single request.
    pub async fn launch(&self, l: &Launch<'_>) -> Result<Launched, LaunchError> {
        let client = self.client(l.offer.region);
        let (image, root_device) = find_image(client, l.offer.arch).await?;
        let (vpc, subnet) = ensure_network(client, &l.offer.zone).await?;
        let deadline = unix(l.deadline).to_string();
        let own = [(TAG, deadline.as_str()), (JOB_TAG, l.job), ("Name", "cloudlift")];

        let group = client
            .create_security_group()
            .group_name(format!("cloudlift-{}-{}", l.job, rand::random::<u32>()))
            .description("cloudlift job: SSH from one address only")
            .vpc_id(&vpc)
            .tag_specifications(tags(ResourceType::SecurityGroup, &own))
            .send()
            .await
            .map_err(explain)?
            .group_id
            .context("AWS returned no firewall group")?;
        allow_ssh(client, &group, l.my_ip).await?;

        let request = client
            .run_instances()
            .image_id(image)
            .instance_type(InstanceType::from(l.offer.instance_type.as_str()))
            .min_count(1)
            .max_count(1)
            .user_data({
                use base64::{Engine, prelude::BASE64_STANDARD};
                BASE64_STANDARD.encode(&l.user_data)
            })
            .instance_initiated_shutdown_behavior(ShutdownBehavior::Terminate)
            .instance_market_options(
                InstanceMarketOptionsRequest::builder()
                    .market_type(MarketType::Spot)
                    .spot_options(
                        SpotMarketOptions::builder()
                            .spot_instance_type(SpotInstanceType::OneTime)
                            .instance_interruption_behavior(InstanceInterruptionBehavior::Terminate)
                            .build(),
                    )
                    .build(),
            )
            // The hop limit keeps containers away from the metadata service.
            .metadata_options(
                InstanceMetadataOptionsRequest::builder()
                    .http_tokens(HttpTokensState::Required)
                    .http_put_response_hop_limit(1)
                    .build(),
            )
            .block_device_mappings(
                BlockDeviceMapping::builder()
                    .device_name(root_device)
                    .ebs(
                        EbsBlockDevice::builder()
                            .volume_size(l.disk as i32)
                            .volume_type(VolumeType::Gp3)
                            .delete_on_termination(true)
                            .build(),
                    )
                    .build(),
            )
            .network_interfaces(
                InstanceNetworkInterfaceSpecification::builder()
                    .device_index(0)
                    .subnet_id(subnet)
                    .groups(&group)
                    .associate_public_ip_address(true)
                    .build(),
            )
            .tag_specifications(tags(ResourceType::Instance, &own))
            .tag_specifications(tags(ResourceType::Volume, &own));
        match request.send().await {
            Ok(out) => {
                let id = out.instances().first().and_then(|i| i.instance_id());
                Ok(Launched { id: id.context("AWS returned no machine")?.into(), group })
            }
            Err(e) => {
                let _ = client.delete_security_group().group_id(&group).send().await;
                let code = e.code().unwrap_or_default().to_string();
                let e = explain(e);
                Err(match code.as_str() {
                    "InsufficientInstanceCapacity"
                    | "InsufficientHostCapacity"
                    | "SpotMaxPriceTooLow"
                    | "Unsupported"
                    | "UnfulfillableCapacity" => LaunchError::NoCapacity(e.to_string()),
                    "MaxSpotInstanceCountExceeded"
                    | "VcpuLimitExceeded"
                    | "InstanceLimitExceeded" => LaunchError::RegionFull(e.to_string()),
                    _ => LaunchError::Other(e),
                })
            }
        }
    }

    /// State and public IP address of a machine. `None` if AWS doesn't know it (yet).
    pub async fn state(
        &self,
        region: &str,
        id: &str,
    ) -> Result<Option<(InstanceStateName, Option<String>, Option<String>)>> {
        let out = match self.client(region).describe_instances().instance_ids(id).send().await {
            Ok(out) => out,
            Err(e) if e.code() == Some("InvalidInstanceID.NotFound") => return Ok(None),
            Err(e) => return Err(explain(e)),
        };
        let instance = out.reservations().iter().flat_map(|r| r.instances()).next();
        Ok(instance.and_then(|i| {
            let reason = i.state_reason().and_then(|r| r.message()).map(Into::into);
            Some((i.state()?.name()?.clone(), i.public_ip_address().map(Into::into), reason))
        }))
    }

    pub async fn terminate(&self, region: &str, id: &str) -> Result<()> {
        self.client(region).terminate_instances().instance_ids(id).send().await.map_err(explain)?;
        Ok(())
    }

    /// Machines of a job that still exist.
    pub async fn machines_of(&self, region: &str, job: &str) -> Result<Vec<String>> {
        let found = live_machines(self.client(region), filter(&format!("tag:{JOB_TAG}"), job));
        Ok(found.await?.into_iter().map(|(id, _)| id).collect())
    }

    /// Deletes the firewall groups of a job. Only possible once its machines are gone.
    pub async fn delete_groups_of(&self, region: &str, job: &str) -> Result<()> {
        let client = self.client(region);
        let f = filter(&format!("tag:{JOB_TAG}"), job);
        let out = client.describe_security_groups().filters(f).send().await.map_err(explain)?;
        for id in out.security_groups().iter().filter_map(|g| g.group_id()) {
            client.delete_security_group().group_id(id).send().await.map_err(explain)?;
        }
        Ok(())
    }

    /// Lets this computer's new address reach the machine, instead of the old one.
    pub async fn replace_ip(&self, region: &str, group: &str, old: &str, new: &str) -> Result<()> {
        let client = self.client(region);
        allow_ssh(client, group, new).await?;
        client
            .revoke_security_group_ingress()
            .group_id(group)
            .ip_protocol("tcp")
            .from_port(22)
            .to_port(22)
            .cidr_ip(format!("{old}/32"))
            .send()
            .await
            .map_err(explain)?;
        Ok(())
    }

    /// Terminates cloudlift's machines past their deadline, in all regions.
    pub async fn remove_expired(&self) {
        let now = unix(SystemTime::now());
        join_all(self.clients.iter().map(async |(region, client)| {
            let machines = match live_machines(client, filter("tag-key", TAG)).await {
                Ok(m) => m,
                Err(e) => {
                    // The price lookup already reports regions that deny access.
                    let text = format!("{e:#}");
                    let denied = ["UnauthorizedOperation", "AuthFailure", "OptInRequired"];
                    if !denied.iter().any(|d| text.starts_with(d)) {
                        say!("warning: couldn't look for old machines in {region}: {text}");
                    }
                    return;
                }
            };
            for (id, tags) in machines {
                if is_expired(&tags, now) {
                    match self.terminate(region, &id).await {
                        Ok(()) => say!("deleted old machine {id} in {region}"),
                        Err(e) => {
                            say!("warning: couldn't delete old machine {id} in {region}: {e:#}")
                        }
                    }
                }
            }
            // Leftover firewall groups are harmless and free, so errors don't matter.
            let groups = client.describe_security_groups().filters(filter("tag-key", TAG));
            if let Ok(out) = groups.send().await {
                for g in out.security_groups().iter().filter(|g| is_expired(g.tags(), now)) {
                    let _ = client
                        .delete_security_group()
                        .set_group_id(g.group_id.clone())
                        .send()
                        .await;
                }
            }
        }))
        .await;
    }
}

/// Machines that match the filter and aren't already being deleted, with their tags.
async fn live_machines(client: &Client, f: Filter) -> Result<Vec<(String, Vec<Tag>)>> {
    let states = ["pending", "running", "stopping", "stopped"].map(String::from).to_vec();
    let states = Filter::builder().name("instance-state-name").set_values(Some(states)).build();
    let mut pages =
        client.describe_instances().filters(f).filters(states).into_paginator().items().send();
    let mut found = Vec::new();
    while let Some(reservation) = pages.next().await {
        for i in reservation.map_err(explain)?.instances() {
            if let Some(id) = i.instance_id() {
                found.push((id.to_string(), i.tags().to_vec()));
            }
        }
    }
    Ok(found)
}

async fn region_offers(
    region: &'static str,
    client: &Client,
    args: &RunArgs,
    vcpus: Option<u32>,
) -> Result<Vec<Offer>> {
    let (types, prices) =
        futures::try_join!(matching_types(client, args, vcpus), prices(client, args))?;
    let offers = prices.into_iter().filter_map(|((instance_type, zone), price)| {
        let arch = *types.get(&instance_type)?;
        Some(Offer { region, zone, instance_type, arch, price })
    });
    Ok(offers.collect())
}

async fn matching_types(
    client: &Client,
    args: &RunArgs,
    vcpus: Option<u32>,
) -> Result<HashMap<String, Arch>> {
    let mut request = client
        .describe_instance_types()
        .filters(filter("supported-usage-class", "spot"))
        .filters(filter("supported-virtualization-type", "hvm"))
        .filters(filter("bare-metal", "false"));
    if let Some(name) = &args.instance {
        request = request.filters(filter("instance-type", name));
    } else {
        // Burstable types can be throttled.
        request = request.filters(filter("burstable-performance-supported", "false"));
        let arch = match args.arch {
            Arch::X86 => "x86_64",
            Arch::Arm => "arm64",
        };
        request = request.filters(filter("processor-info.supported-architecture", arch));
        if let Some(most) = vcpus {
            // AWS can only filter by exact sizes. These are the ones that exist, up to 128.
            let sizes = [1, 2, 4, 6, 8, 12, 16, 24, 32, 36, 40, 48, 64, 72, 80, 96, 112, 128];
            let sizes = sizes.iter().filter(|s| (args.vcpu..=most).contains(s));
            let values: Vec<String> = sizes.map(|s| s.to_string()).collect();
            if values.is_empty() {
                return Ok(HashMap::new());
            }
            let f = Filter::builder().name("vcpu-info.default-vcpus").set_values(Some(values));
            request = request.filters(f.build());
        }
    }
    let mut pages = request.into_paginator().items().send();
    let mut types = HashMap::new();
    while let Some(t) = pages.next().await {
        let t = t.map_err(explain)?;
        let Some(name) = t.instance_type().map(|n| n.as_str().to_string()) else { continue };
        let supported = t.processor_info().map(|p| p.supported_architectures()).unwrap_or_default();
        let arch = if supported.contains(&ArchitectureType::X8664) {
            Arch::X86
        } else if supported.contains(&ArchitectureType::Arm64) {
            Arch::Arm
        } else {
            continue;
        };
        let vcpus = t.v_cpu_info().and_then(|v| v.default_v_cpus()).unwrap_or(0) as i64;
        let memory = t.memory_info().and_then(|m| m.size_in_mib()).unwrap_or(0);
        let fits = arch == args.arch
            && vcpus >= args.vcpu as i64
            && memory >= args.memory as i64 * 1024
            && !name.contains("-flex.");
        if args.instance.is_some() || fits {
            types.insert(name, arch);
        }
    }
    Ok(types)
}

/// Current spot prices by instance type and zone.
async fn prices(client: &Client, args: &RunArgs) -> Result<HashMap<(String, String), f64>> {
    let mut request = client
        .describe_spot_price_history()
        .product_descriptions("Linux/UNIX")
        .start_time(DateTime::from(SystemTime::now()));
    if let Some(name) = &args.instance {
        request = request.filters(filter("instance-type", name));
    }
    let mut pages = request.into_paginator().items().send();
    let mut prices = HashMap::new();
    while let Some(p) = pages.next().await {
        let p = p.map_err(explain)?;
        let (Some(t), Some(zone)) = (p.instance_type(), p.availability_zone()) else { continue };
        // Newest first, so the first entry is the current price.
        if let Some(price) = p.spot_price().and_then(|p| p.parse::<f64>().ok()) {
            prices.entry((t.as_str().to_string(), zone.to_string())).or_insert(price);
        }
    }
    Ok(prices)
}

/// The newest ECS-optimized Amazon Linux 2023 image, which already contains Docker.
async fn find_image(client: &Client, arch: Arch) -> Result<(String, String)> {
    let suffix = match arch {
        Arch::X86 => "x86_64",
        Arch::Arm => "arm64",
    };
    let out = client
        .describe_images()
        .owners("amazon")
        .filters(filter("name", format!("al2023-ami-ecs-hvm-2023*-{suffix}")))
        .filters(filter("state", "available"))
        .send()
        .await
        .map_err(explain)?;
    let newest = out.images().iter().max_by_key(|i| i.creation_date());
    let newest = newest.context("Amazon's machine image wasn't found")?;
    Ok((
        newest.image_id().context("image without ID")?.into(),
        newest.root_device_name().unwrap_or("/dev/xvda").into(),
    ))
}

async fn allow_ssh(client: &Client, group: &str, ip: &str) -> Result<()> {
    let r = client
        .authorize_security_group_ingress()
        .group_id(group)
        .ip_protocol("tcp")
        .from_port(22)
        .to_port(22)
        .cidr_ip(format!("{ip}/32"))
        .send()
        .await;
    match r {
        Err(e) if e.code() != Some("InvalidPermission.Duplicate") => Err(explain(e)),
        _ => Ok(()),
    }
}

/// Finds or creates cloudlift's own network in a region, and its subnet in a zone. Every step
/// checks what exists, so a run that was stopped halfway is completed by the next one.
async fn ensure_network(client: &Client, zone: &str) -> Result<(String, String)> {
    let ours = || filter(&format!("tag:{TAG}"), "network");

    let found = client.describe_vpcs().filters(ours()).send().await.map_err(explain)?;
    // Two first runs at the same time can create two networks; always use the same one.
    let vpc = match found.vpcs().iter().filter_map(|v| v.vpc_id()).min() {
        Some(id) => id.to_string(),
        None => {
            say!("creating cloudlift's own network for {}", &zone[..zone.len() - 1]);
            let r = client
                .create_vpc()
                .cidr_block("10.77.0.0/16")
                .tag_specifications(network_tags(ResourceType::Vpc));
            let vpc = r.send().await.map_err(explain)?.vpc;
            vpc.and_then(|v| v.vpc_id).context("AWS returned no network")?
        }
    };
    let in_vpc = || filter("vpc-id", &vpc);

    let found = client
        .describe_internet_gateways()
        .filters(filter("attachment.vpc-id", &vpc))
        .send()
        .await
        .map_err(explain)?;
    let gateway = match found.internet_gateways().iter().find_map(|g| g.internet_gateway_id()) {
        Some(id) => id.to_string(),
        None => {
            let r = client
                .create_internet_gateway()
                .tag_specifications(network_tags(ResourceType::InternetGateway));
            let gateway = r.send().await.map_err(explain)?.internet_gateway;
            let id = gateway.and_then(|g| g.internet_gateway_id).context("no gateway")?;
            let attach = client.attach_internet_gateway().internet_gateway_id(&id).vpc_id(&vpc);
            attach.send().await.map_err(explain)?;
            id
        }
    };

    let found = client.describe_route_tables().filters(ours()).filters(in_vpc());
    let found = found.send().await.map_err(explain)?;
    let table = match found.route_tables().first() {
        Some(t) => t.clone(),
        None => {
            let r = client
                .create_route_table()
                .vpc_id(&vpc)
                .tag_specifications(network_tags(ResourceType::RouteTable));
            r.send().await.map_err(explain)?.route_table.context("no route table")?
        }
    };
    let table_id = table.route_table_id().context("route table without ID")?;
    if !table.routes().iter().any(|r| r.gateway_id() == Some(&gateway)) {
        let r = client
            .create_route()
            .route_table_id(table_id)
            .destination_cidr_block("0.0.0.0/0")
            .gateway_id(&gateway);
        r.send().await.map_err(explain)?;
    }

    let found = client
        .describe_subnets()
        .filters(ours())
        .filters(in_vpc())
        .filters(filter("availability-zone", zone))
        .send()
        .await
        .map_err(explain)?;
    let subnet = match found.subnets().iter().find_map(|s| s.subnet_id()) {
        Some(id) => id.to_string(),
        None => {
            let index = zone.bytes().last().context("empty zone name")?.saturating_sub(b'a');
            let r = client
                .create_subnet()
                .vpc_id(&vpc)
                .availability_zone(zone)
                .cidr_block(format!("10.77.{index}.0/24"))
                .tag_specifications(network_tags(ResourceType::Subnet));
            let subnet = r.send().await.map_err(explain)?.subnet;
            subnet.and_then(|s| s.subnet_id).context("AWS returned no subnet")?
        }
    };
    if !table.associations().iter().any(|a| a.subnet_id() == Some(&subnet)) {
        let r = client.associate_route_table().route_table_id(table_id).subnet_id(&subnet);
        r.send().await.map_err(explain)?;
    }
    Ok((vpc, subnet))
}

/// Used by callers that poll AWS.
pub const POLL: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(value: &str) -> Vec<Tag> {
        vec![Tag::builder().key(TAG).value(value).build()]
    }

    #[test]
    fn only_tagged_deadlines_in_the_past_expire() {
        assert!(is_expired(&tag("99"), 100));
        assert!(!is_expired(&tag("101"), 100));
        assert!(!is_expired(&tag("network"), 100));
        assert!(!is_expired(&[Tag::builder().key("other").value("1").build()], 100));
    }
}

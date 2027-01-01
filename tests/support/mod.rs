//! A fake AWS for tests: winterbaume keeps the state, QEMU provides real machines if a test
//! wants them, and this helper fills the gaps and causes the failures.
#![allow(dead_code)] // Not every test file uses everything.

pub mod git_server;
pub mod vm;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use winterbaume_core::{MockRequest, MockResponse, MockService};
use winterbaume_ec2::Ec2Service;

type Params = HashMap<String, String>;

/// A spot price, with the size of its machine.
#[derive(Clone)]
pub struct Price {
    pub region: &'static str,
    pub instance_type: &'static str,
    pub vcpus: u32,
    pub memory_gb: u32,
    pub price: &'static str,
}

pub fn price(
    region: &'static str,
    instance_type: &'static str,
    vcpus: u32,
    memory_gb: u32,
    price: &'static str,
) -> Price {
    Price { region, instance_type, vcpus, memory_gb, price }
}

#[derive(Default)]
struct Behaviour {
    prices: Vec<Price>,
    no_capacity: HashSet<&'static str>,
    denied_regions: HashSet<&'static str>,
    /// How many price lookups in a region still get no answer.
    unanswered_prices: HashMap<&'static str, u32>,
    /// Answers of the next terminate requests that fail.
    failing_terminates: u32,
    /// The launch creates the machine, but the answer is an error.
    lose_launch_answer: bool,
    /// Seconds a launch request takes.
    slow_launch: u64,
    /// The machine stops reading uploaded files early and fails.
    fail_unpacking: bool,
    /// Start a real machine on launch.
    vms: bool,
    /// Machines have no address yet, so cloudlift can't connect.
    hide_addresses: bool,
    public_ip: String,
    /// A bare repo that is served under /repo.git, and the password it needs.
    repo: Option<(PathBuf, Option<String>)>,
}

struct State {
    ec2: Ec2Service,
    behaviour: Mutex<Behaviour>,
    machines: Mutex<HashMap<String, Option<vm::Vm>>>,
    /// Every action and its parameters, in order.
    log: Mutex<Vec<(String, String, Params)>>,
    /// Whether each request for the repo came with a password.
    repo_log: Mutex<Vec<bool>>,
}

pub struct FakeAws {
    state: Arc<State>,
    runtime: tokio::runtime::Runtime,
    address: String,
    // After the machines, so that they are stopped before the next test may start some.
    slot: Option<vm::Slot>,
}

fn error(code: &str, message: &str, status: u16) -> MockResponse {
    MockResponse::xml(
        status,
        format!(
            "<Response><Errors><Error><Code>{code}</Code><Message>{message}</Message></Error>\
             </Errors><RequestID>x</RequestID></Response>"
        ),
    )
}

fn answer(action: &str, inner: String) -> MockResponse {
    MockResponse::xml(
        200,
        format!(
            "<{action}Response xmlns=\"http://ec2.amazonaws.com/doc/2016-11-15/\">\
             <requestId>x</requestId>{inner}</{action}Response>"
        ),
    )
}

/// All texts between `start` and the next `<`.
fn texts<'a>(xml: &'a str, start: &str) -> Vec<&'a str> {
    xml.split(start).skip(1).map(|s| s.split('<').next().unwrap()).collect()
}

impl State {
    async fn winterbaume(&self, region: &str, query: Bytes) -> MockResponse {
        let mut headers = http::HeaderMap::new();
        headers.insert("content-type", "application/x-www-form-urlencoded".parse().unwrap());
        let uri = format!("https://ec2.{region}.amazonaws.com/");
        self.ec2.handle(MockRequest { method: "POST".into(), uri, headers, body: query }).await
    }

    async fn handle(self: Arc<Self>, region: String, body: Bytes) -> MockResponse {
        let params: Params = form_urlencoded::parse(&body).into_owned().collect();
        let action = params.get("Action").cloned().unwrap_or_default();
        self.log.lock().unwrap().push((region.clone(), action.clone(), params.clone()));
        if self.behaviour.lock().unwrap().denied_regions.contains(region.as_str()) {
            return error("UnauthorizedOperation", "explicit deny (fake)", 403);
        }
        match action.as_str() {
            "DescribeSpotPriceHistory" => self.prices(&region),
            "DescribeInstanceTypes" => self.instance_types(&region),
            "DescribeImages" => answer(
                &action,
                "<imagesSet><item><imageId>ami-1</imageId><creationDate>2027</creationDate>\
                 <rootDeviceName>/dev/xvda</rootDeviceName></item></imagesSet>"
                    .into(),
            ),
            "RunInstances" => self.run_instances(region, params, body).await,
            "DescribeInstances" => {
                let mut r = self.winterbaume(&region, body).await;
                if self.behaviour.lock().unwrap().hide_addresses {
                    return r;
                }
                let mut xml = String::from_utf8(r.body.to_vec()).unwrap();
                for (id, vm) in self.machines.lock().unwrap().iter() {
                    // Without a machine behind it, nothing answers on this address.
                    let ip = vm.as_ref().map_or("127.0.0.1", |v| &v.ip);
                    let start = format!("<instanceId>{id}</instanceId>");
                    xml = xml.replace(&start, &format!("{start}<ipAddress>{ip}</ipAddress>"));
                }
                r.body = xml.into();
                r
            }
            "TerminateInstances" => {
                {
                    let mut b = self.behaviour.lock().unwrap();
                    if b.failing_terminates > 0 {
                        b.failing_terminates -= 1;
                        return error("UnauthorizedOperation", "try later (fake)", 403);
                    }
                }
                for (key, id) in &params {
                    if key.starts_with("InstanceId.")
                        && let Some(Some(vm)) = self.machines.lock().unwrap().get(id)
                    {
                        vm.kill();
                    }
                }
                self.winterbaume(&region, body).await
            }
            _ => self.winterbaume(&region, body).await,
        }
    }

    /// Whether the connection breaks instead of an answer.
    fn breaks_connection(&self, region: &str, body: &[u8]) -> bool {
        let is_price = form_urlencoded::parse(body)
            .any(|(k, v)| k == "Action" && v == "DescribeSpotPriceHistory");
        let mut b = self.behaviour.lock().unwrap();
        match b.unanswered_prices.get_mut(region) {
            Some(left) if is_price && *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        }
    }

    /// Serves a repo as plain files, which is enough for cloning.
    fn serve_repo(&self, path: &str, headers: &http::HeaderMap) -> Response<Full<Bytes>> {
        let repo = self.behaviour.lock().unwrap().repo.clone();
        let sent = headers.get("authorization").and_then(|v| v.to_str().ok());
        self.repo_log.lock().unwrap().push(sent.is_some());
        let answer = |status: u16, body: Vec<u8>| {
            Response::builder()
                .status(status)
                .header("www-authenticate", "Basic realm=\"test\"")
                .body(Full::new(Bytes::from(body)))
                .unwrap()
        };
        let Some((folder, password)) = repo else { return answer(404, vec![]) };
        if let Some(password) = password {
            use base64::{Engine, prelude::BASE64_STANDARD};
            let expected = format!("Basic {}", BASE64_STANDARD.encode(format!("me:{password}")));
            if sent != Some(&expected) {
                return answer(401, vec![]);
            }
        }
        assert!(!path.contains(".."));
        std::fs::read(folder.join(path)).map_or_else(|_| answer(404, vec![]), |b| answer(200, b))
    }

    fn prices(&self, region: &str) -> MockResponse {
        let b = self.behaviour.lock().unwrap();
        let items = b.prices.iter().filter(|p| p.region == region).map(|p| {
            format!(
                "<item><instanceType>{}</instanceType><spotPrice>{}</spotPrice>\
                 <productDescription>Linux/UNIX</productDescription>\
                 <availabilityZone>{region}a</availabilityZone></item>",
                p.instance_type, p.price
            )
        });
        let set: String = items.collect();
        answer(
            "DescribeSpotPriceHistory",
            format!("<spotPriceHistorySet>{set}</spotPriceHistorySet>"),
        )
    }

    fn instance_types(&self, region: &str) -> MockResponse {
        let b = self.behaviour.lock().unwrap();
        let items = b.prices.iter().filter(|p| p.region == region).map(|p| {
            format!(
                "<item><instanceType>{}</instanceType>\
                 <processorInfo><supportedArchitectures><item>x86_64</item></supportedArchitectures></processorInfo>\
                 <vCpuInfo><defaultVCpus>{}</defaultVCpus></vCpuInfo>\
                 <memoryInfo><sizeInMiB>{}</sizeInMiB></memoryInfo></item>",
                p.instance_type,
                p.vcpus,
                p.memory_gb * 1024
            )
        });
        let set: String = items.collect();
        answer("DescribeInstanceTypes", format!("<instanceTypeSet>{set}</instanceTypeSet>"))
    }

    async fn run_instances(
        self: Arc<Self>,
        region: String,
        params: Params,
        body: Bytes,
    ) -> MockResponse {
        let (slow, lose, vms, fail_unpacking) = {
            let b = self.behaviour.lock().unwrap();
            if b.no_capacity.contains(params["InstanceType"].as_str()) {
                return error("InsufficientInstanceCapacity", "no capacity (fake)", 400);
            }
            (b.slow_launch, b.lose_launch_answer, b.vms, b.fail_unpacking)
        };
        let r = self.winterbaume(&region, body).await;
        let xml = String::from_utf8(r.body.to_vec()).unwrap();
        let id = texts(&xml, "<instanceId>")[0].to_string();
        let vm = vms.then(|| vm::Vm::boot(&params["UserData"], fail_unpacking));
        if let Some(vm) = &vm {
            // A machine that powers off is terminated, as with shutdown behaviour "terminate".
            let (ended, state, id) = (vm.ended(), self.clone(), id.clone());
            tokio::spawn(async move {
                let _ = ended.await;
                let q = format!("Action=TerminateInstances&Version=2016-11-15&InstanceId.1={id}");
                state.winterbaume(&region, q.into()).await;
            });
        }
        self.machines.lock().unwrap().insert(id, vm);
        tokio::time::sleep(Duration::from_secs(slow)).await;
        if lose {
            return error("Unknown", "the answer got lost (fake)", 400);
        }
        r
    }
}

/// The region from the request's signature, because all regions share one address.
fn region_of(headers: &http::HeaderMap) -> String {
    let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or_default();
    auth.split('/').nth(2).unwrap_or("none").to_string()
}

impl FakeAws {
    pub fn start(prices: &[Price]) -> Self {
        let behaviour = Behaviour {
            prices: prices.to_vec(),
            public_ip: "203.0.113.1".into(),
            ..Default::default()
        };
        let state = Arc::new(State {
            ec2: Ec2Service::new(),
            behaviour: Mutex::new(behaviour),
            machines: Default::default(),
            log: Default::default(),
            repo_log: Default::default(),
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = state.clone();
        runtime.spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = server.clone();
                let service = service_fn(move |r: Request<Incoming>| {
                    let state = state.clone();
                    async move {
                        if r.uri().path() == "/ip" {
                            let ip = state.behaviour.lock().unwrap().public_ip.clone();
                            return Ok(Response::new(Full::new(Bytes::from(ip + "\n"))));
                        }
                        if let Some(path) = r.uri().path().strip_prefix("/repo.git/") {
                            return Ok(state.serve_repo(path, r.headers()));
                        }
                        let region = region_of(r.headers());
                        let body = r.into_body().collect().await?.to_bytes();
                        let breaks = state.breaks_connection(&region, &body);
                        let m = state.handle(region, body).await;
                        if breaks {
                            return Err("no answer (fake)".into());
                        }
                        let mut response = Response::new(Full::new(m.body));
                        *response.status_mut() = http::StatusCode::from_u16(m.status).unwrap();
                        *response.headers_mut() = m.headers;
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(response)
                    }
                });
                let http = hyper::server::conn::http1::Builder::new();
                tokio::spawn(http.serve_connection(TokioIo::new(stream), service));
            }
        });
        FakeAws { state, runtime, address, slot: None }
    }

    /// A fake AWS whose machines are real virtual machines.
    pub fn with_vms() -> Self {
        vm::prepare_image();
        let slot = vm::Slot::take();
        let mut aws = Self::start(&[price("eu-north-1", "c5a.large", 2, 4, "0.0105")]);
        aws.slot = Some(slot);
        aws.set(|b| b.vms = true);
        aws
    }

    fn set(&self, f: impl FnOnce(&mut Behaviour)) {
        f(&mut self.state.behaviour.lock().unwrap());
    }
    pub fn no_capacity(&self, instance_type: &'static str) {
        self.set(|b| {
            b.no_capacity.insert(instance_type);
        });
    }
    pub fn deny(&self, region: &'static str) {
        self.set(|b| {
            b.denied_regions.insert(region);
        });
    }
    /// The next price lookups in a region get no answer.
    pub fn leave_prices_unanswered(&self, region: &'static str, count: u32) {
        self.set(|b| {
            b.unanswered_prices.insert(region, count);
        });
    }
    pub fn fail_terminates(&self, count: u32) {
        self.set(|b| b.failing_terminates = count);
    }
    pub fn lose_launch_answer(&self) {
        self.set(|b| b.lose_launch_answer = true);
    }
    pub fn slow_launch(&self, seconds: u64) {
        self.set(|b| b.slow_launch = seconds);
    }
    pub fn fail_unpacking(&self) {
        self.set(|b| b.fail_unpacking = true);
    }
    pub fn hide_addresses(&self, hide: bool) {
        self.set(|b| b.hide_addresses = hide);
    }
    pub fn change_public_ip(&self, ip: &str) {
        self.set(|b| b.public_ip = ip.into());
    }

    /// Serves a bare repo to the virtual machines and returns its address.
    pub fn serve_repo(&self, folder: &std::path::Path, password: Option<&str>) -> String {
        git_server::git(folder, &["update-server-info"]);
        self.set(|b| b.repo = Some((folder.into(), password.map(String::from))));
        let port = self.address.rsplit(':').next().unwrap();
        format!("http://{}:{port}/repo.git", git_server::HOST)
    }
    /// Whether each request for the repo came with a password.
    pub fn repo_requests(&self) -> Vec<bool> {
        self.state.repo_log.lock().unwrap().clone()
    }
    pub fn ssh_server(&self, repo: PathBuf) -> git_server::SshServer {
        git_server::SshServer::start(&self.runtime, repo)
    }

    /// The `cloudlift` binary, connected to this fake AWS.
    pub fn cloudlift(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_cloudlift"));
        c.args(args)
            .current_dir(empty_folder())
            .env_remove("SSH_AUTH_SOCK")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("AWS_PROFILE")
            .env("AWS_CONFIG_FILE", "/dev/null")
            .env("AWS_SHARED_CREDENTIALS_FILE", "/dev/null")
            .env("AWS_ACCESS_KEY_ID", "test")
            .env("AWS_SECRET_ACCESS_KEY", "test")
            .env("AWS_ENDPOINT_URL", &self.address)
            .env("CLOUDLIFT_TEST_IP_URL", format!("{}/ip", self.address))
            .env("CLOUDLIFT_TEST_SSH_PORT", vm::SSH_PORT.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.cloudlift(args).output().unwrap()
    }

    /// Sends a request to the fake AWS, past cloudlift.
    fn query(&self, region: &str, query: &str) -> String {
        let q = Bytes::from(format!("{query}&Version=2016-11-15"));
        let r = self.runtime.block_on(self.state.winterbaume(region, q));
        String::from_utf8(r.body.to_vec()).unwrap()
    }

    /// Creates a machine that an earlier run left behind.
    pub fn old_machine(&self, region: &str, tag: Option<(&str, &str)>) -> String {
        let tags = tag.map_or(String::new(), |(k, v)| {
            format!("&TagSpecification.1.ResourceType=instance&TagSpecification.1.Tag.1.Key={k}&TagSpecification.1.Tag.1.Value={v}")
        });
        let q = format!(
            "Action=RunInstances&InstanceType=c5.large&ImageId=ami-1&MinCount=1&MaxCount=1{tags}"
        );
        texts(&self.query(region, &q), "<instanceId>")[0].to_string()
    }

    /// All machines that aren't terminated.
    pub fn live_machines(&self) -> Vec<String> {
        let mut live = Vec::new();
        for region in
            ["eu-central-1", "eu-north-1", "eu-south-1", "eu-south-2", "eu-west-1", "eu-west-3"]
        {
            let xml = self.query(
                region,
                "Action=DescribeInstances&Filter.1.Name=instance-state-name&Filter.1.Value.1=running",
            );
            live.extend(texts(&xml, "<instanceId>").into_iter().map(String::from));
        }
        live
    }

    /// Parameters of all requests with this action.
    pub fn requests(&self, action: &str) -> Vec<(String, Params)> {
        let log = self.state.log.lock().unwrap();
        log.iter().filter(|(_, a, _)| a == action).map(|(r, _, p)| (r.clone(), p.clone())).collect()
    }

    /// Every test ends with this: no machine, disk or firewall group is left.
    pub fn assert_nothing_left(&self) {
        assert_eq!(self.live_machines(), Vec::<String>::new(), "machines are left over");
        for vm in self.state.machines.lock().unwrap().values().flatten() {
            vm.assert_gone();
        }
        let groups = self.query("eu-north-1", "Action=DescribeSecurityGroups");
        assert!(!groups.contains("cloudlift job"), "a firewall group is left over");
    }

    /// The virtual machine of the only job.
    pub fn with_vm<T>(&self, f: impl FnOnce(&vm::Vm) -> T) -> T {
        let machines = self.state.machines.lock().unwrap();
        f(machines.values().flatten().next().expect("a virtual machine"))
    }

    pub fn wait_for(&self, what: &str, seconds: u64, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(seconds), "waited too long for {what}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Where cloudlift runs if the test doesn't say anything else.
fn empty_folder() -> &'static std::path::Path {
    static FOLDER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    FOLDER.get_or_init(|| {
        let folder = std::env::temp_dir().join("cloudlift-test-empty");
        std::fs::create_dir_all(&folder).unwrap();
        folder
    })
}

pub fn signal(child: &std::process::Child, name: &str) {
    assert!(Command::new("kill").args([name, &child.id().to_string()]).status().unwrap().success());
}

pub fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

pub fn cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
    let base =
        base.unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cache"));
    base.join("cloudlift-test")
}

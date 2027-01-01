//! One `cloudlift run` from start to end. Whatever happens in between, `run` ends by deleting
//! the machine and checking that it is gone.

use crate::{
    aws::{Aws, Launch, LaunchError, Offer, POLL},
    cli::{RunArgs, resolve_command},
    git::{self, CloneWay},
    say,
    settings::{RESULTS_ALLOWANCE, Settings},
    ssh::{Input, Keys, Session, Stream},
    sync::Source,
};
use anyhow::{Context, Result, anyhow, bail};
use aws_sdk_ec2::types::InstanceStateName;
use futures::FutureExt;
use std::{
    collections::BTreeSet,
    io::{Seek, Write},
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    signal::unix::{SignalKind, signal},
    time::{sleep, timeout},
};

/// Exit code when cloudlift itself fails, as with `docker run`.
const FAILED: i32 = 125;
const TIMED_OUT: i32 = 124;
/// How many offers to try before giving up.
const MAX_ATTEMPTS: usize = 20;

const NOTHING: Input<'static> = Input::Bytes(b"");

enum Outcome {
    Finished(i32),
    TimedOut,
    Stopped(i32),
    Failed(anyhow::Error),
}

/// A machine that was launched, and what is needed to find and delete it.
#[derive(Clone)]
struct Machine {
    region: &'static str,
    id: String,
    group: String,
    offer: Offer,
    launched: Instant,
}

struct Job {
    id: String,
    args: RunArgs,
    env: Vec<String>,
    settings: Settings,
    aws: Aws,
    keys: Keys,
    /// The local folder, known once it has been read.
    source: std::sync::OnceLock<Arc<Source>>,
    /// Whether the job started, so that there can be results.
    started: AtomicBool,
    /// Held while a launch request is under way. Cleanup waits for it, so that it can't miss a
    /// machine that AWS is just creating.
    launching: tokio::sync::Mutex<()>,
    machines: Mutex<Vec<Machine>>,
    /// Regions in which a launch was attempted.
    regions: Mutex<BTreeSet<&'static str>>,
    my_ip: Mutex<String>,
    session: tokio::sync::Mutex<Option<Arc<Session>>>,
    /// Whether the machine was connected before, and whether that connection is lost.
    connected_once: AtomicBool,
    lost: AtomicBool,
    /// When the machine's watchdog was last reset, which is also the machine's last answer.
    last_reset: Mutex<Option<Instant>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub async fn run(args: RunArgs, env: Vec<String>) -> i32 {
    // Before Ctrl-C is handled, so that it also stops a slow credential lookup.
    let aws = match Aws::connect().await {
        Ok(aws) => aws,
        Err(e) => {
            say!("error: {e:#}");
            return FAILED;
        }
    };
    let stop = match stop_signal() {
        Ok(s) => s,
        Err(e) => {
            say!("error: {e:#}");
            return FAILED;
        }
    };
    let keys = match Keys::generate() {
        Ok(k) => k,
        Err(e) => {
            say!("error: {e:#}");
            return FAILED;
        }
    };
    let job = Arc::new(Job {
        id: format!("{:016x}", rand::random::<u64>()),
        args,
        env,
        settings: Settings::load(),
        aws,
        keys,
        source: Default::default(),
        started: Default::default(),
        launching: Default::default(),
        machines: Default::default(),
        regions: Default::default(),
        my_ip: Default::default(),
        session: Default::default(),
        connected_once: Default::default(),
        lost: Default::default(),
        last_reset: Default::default(),
    });

    let old_machines = tokio::spawn({
        let job = job.clone();
        async move { job.aws.remove_expired().await }
    });

    let work = AssertUnwindSafe(job.clone().execute()).catch_unwind();
    let outcome = tokio::select! {
        biased;
        code = stop => Outcome::Stopped(code),
        r = work => match r {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => Outcome::Failed(e),
            Err(_) => Outcome::Failed(anyhow!("internal error")),
        },
    };
    let mut code = match outcome {
        Outcome::Finished(code) => code,
        Outcome::TimedOut => TIMED_OUT,
        Outcome::Stopped(code) => {
            say!("stopping");
            code
        }
        Outcome::Failed(e) => {
            say!("error: {e:#}");
            FAILED
        }
    };

    if let Err(e) = job.clean_up().await {
        say!("error: couldn't confirm that the machine is gone: {e:#}");
        say!("it shuts itself down within {}", humantime::format_duration(job.longest_countdown()));
        if code == 0 {
            code = FAILED;
        }
    }
    let _ = timeout(Duration::from_secs(10), old_machines).await;
    code
}

/// Resolves to the exit code when the user or the system asks cloudlift to stop.
fn stop_signal() -> Result<impl Future<Output = i32>> {
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = int.recv() => 130,
            _ = term.recv() => 143,
            _ = hup.recv() => 129,
        }
    })
}

async fn public_ip(url: String) -> Result<String> {
    let lookup = tokio::task::spawn_blocking(move || -> Result<String> {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .ip_family(ureq::config::IpFamily::Ipv4Only)
            .build()
            .new_agent();
        let text = agent.get(&url).call()?.body_mut().read_to_string()?;
        let ip: std::net::Ipv4Addr = text.trim().parse().context("unexpected answer")?;
        Ok(ip.to_string())
    });
    lookup.await?.context("couldn't find out this computer's public IP address")
}

impl Job {
    fn longest_countdown(&self) -> Duration {
        self.settings.countdown.max(self.settings.startup_countdown)
    }

    async fn execute(self: Arc<Self>) -> Result<Outcome> {
        let scan = {
            let (workdir, upload) = (self.args.workdir.clone(), self.args.upload.clone());
            tokio::task::spawn_blocking(move || Source::scan(&workdir, &upload))
        };
        let (offers, ip, scanned) = futures::try_join!(
            self.aws.offers(&self.args),
            public_ip(self.settings.ip_url.clone()),
            async { scan.await? }
        )?;
        *lock(&self.my_ip) = ip;
        let (source, unmatched) = scanned;
        for pattern in unmatched {
            say!("warning: --upload {pattern} matches nothing");
        }
        let _ = self.source.set(Arc::new(source));

        let machine = self.launch(offers).await?;
        let end = machine.launched + self.args.timeout;
        let job = async {
            let outcome = match tokio::time::timeout_at(end.into(), self.use_machine(&machine))
                .await
            {
                Ok(outcome) => outcome?,
                Err(_) => {
                    say!("timeout of {} reached", humantime::format_duration(self.args.timeout));
                    Outcome::TimedOut
                }
            };
            if self.started.load(Relaxed) {
                if let Err(e) = self.bring_back(&machine, end).await {
                    say!("error: couldn't fetch the results: {e:#}");
                    if matches!(outcome, Outcome::Finished(0)) {
                        return Ok(Outcome::Finished(FAILED));
                    }
                }
            }
            Ok(outcome)
        };
        tokio::select! {
            r = job => r,
            e = self.keep_alive(&machine) => Err(e),
        }
    }

    /// Launches the cheapest offer that is available.
    async fn launch(self: &Arc<Self>, offers: Vec<Offer>) -> Result<Machine> {
        let mut full = BTreeSet::new();
        let mut last_error = String::new();
        for offer in offers.into_iter().take(MAX_ATTEMPTS) {
            if full.contains(offer.region) {
                continue;
            }
            // A task of its own: it finishes even if the user presses Ctrl-C meanwhile.
            let job = self.clone();
            let attempt = offer.clone();
            match tokio::spawn(async move { job.launch_one(attempt).await }).await? {
                Ok(machine) => {
                    let Offer { zone, instance_type, price, .. } = &machine.offer;
                    say!("launched {instance_type} in {zone} for ${price:.4} per hour");
                    return Ok(machine);
                }
                Err(LaunchError::NoCapacity(e)) => {
                    say!(
                        "no capacity for {} in {}, trying the next",
                        offer.instance_type,
                        offer.zone
                    );
                    last_error = e;
                }
                Err(LaunchError::RegionFull(e)) => {
                    say!("the spot quota in {} is used up, trying other regions", offer.region);
                    full.insert(offer.region);
                    last_error = e;
                }
                Err(LaunchError::Other(e)) => return Err(e.context("couldn't launch a machine")),
            }
        }
        bail!("no spot machine is available right now. The last answer was: {last_error}")
    }

    async fn launch_one(self: Arc<Self>, offer: Offer) -> Result<Machine, LaunchError> {
        let _guard = self.launching.lock().await;
        lock(&self.regions).insert(offer.region);
        let my_ip = lock(&self.my_ip).clone();
        let launched = self
            .aws
            .launch(&Launch {
                job: &self.id,
                offer: &offer,
                disk: self.args.disk,
                deadline: SystemTime::now() + self.args.timeout + RESULTS_ALLOWANCE,
                user_data: self.user_data()?,
                my_ip: &my_ip,
            })
            .await?;
        let machine = Machine {
            region: offer.region,
            id: launched.id,
            group: launched.group,
            offer,
            launched: Instant::now(),
        };
        lock(&self.machines).push(machine.clone());
        Ok(machine)
    }

    fn user_data(&self) -> Result<String> {
        use base64::{Engine, prelude::BASE64_STANDARD};
        let script = BASE64_STANDARD.encode(include_str!("../machine/cloudlift-machine.sh"));
        let host_private: String =
            self.keys.host_private()?.lines().map(|l| format!("    {l}\n")).collect();
        let countdown = self.settings.startup_countdown.as_secs().to_string();
        Ok(include_str!("../machine/cloud-init.yaml")
            .replace("@STARTUP_COUNTDOWN@", &countdown)
            .replace("@MACHINE_SCRIPT@", &script)
            .replace("@CLIENT_PUBLIC_KEY@", &self.keys.client_public()?)
            .replace("@HOST_PRIVATE_KEY@", host_private.trim_end())
            .replace("@HOST_PUBLIC_KEY@", &self.keys.host_public()?))
    }

    async fn use_machine(&self, machine: &Machine) -> Result<Outcome> {
        self.reset_watchdog(machine).await?;
        say!("connected after {}s", machine.launched.elapsed().as_secs());

        futures::try_join!(self.pull(machine), self.upload(machine))?;

        let folder =
            self.source()?.folder.to_str().context("the folder's name isn't valid UTF-8")?;
        let mut start = vec![self.args.image.clone(), folder.into(), self.env.len().to_string()];
        start.extend(self.env.iter().cloned());
        start.extend(resolve_command(&self.args.command));
        let stdin: Vec<u8> = start.iter().flat_map(|s| [s.as_bytes(), b"\0"].concat()).collect();
        let started = self.call(machine, "start", Input::Bytes(&stdin)).await?;
        match started.code {
            0 => {}
            // The command doesn't exist or can't be executed, as in a shell.
            code @ (126 | 127) => {
                say!("{}", started.stderr.trim());
                return Ok(Outcome::Finished(code as i32));
            }
            _ => bail!("couldn't start the container: {}", started.stderr.trim()),
        }

        self.started.store(true, Relaxed);

        self.stream_output(machine).await?;
        let waited = self.call(machine, "wait", NOTHING).await?;
        let code = waited.stdout.trim().parse();
        Ok(Outcome::Finished(
            code.with_context(|| format!("couldn't read the exit code: {}", waited.stderr.trim()))?,
        ))
    }

    fn source(&self) -> Result<&Arc<Source>> {
        self.source.get().context("the local folder wasn't read")
    }

    /// Works on the local folder in a thread of its own. This can take minutes, and meanwhile
    /// the watchdog, the timeout and Ctrl-C must keep working.
    async fn locally<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Source) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let source = self.source()?.clone();
        tokio::task::spawn_blocking(move || work(&source)).await?
    }

    async fn pull(&self, machine: &Machine) -> Result<()> {
        let pulled =
            self.call(machine, &format!("pull {}", quote(&self.args.image)), NOTHING).await?;
        if pulled.code != 0 {
            bail!("couldn't get the image {}: {}", self.args.image, pulled.stderr.trim());
        }
        say!("image: {}", pulled.stdout.trim());
        Ok(())
    }

    /// Recreates the local folder on the machine.
    async fn upload(&self, machine: &Machine) -> Result<()> {
        let source = self.source()?;
        if source.is_repo {
            let mut known = Vec::new();
            if self.clone_remote(machine).await? {
                let candidates = self.locally(Source::candidates).await?;
                let found =
                    self.done(machine, "known", Input::Bytes(candidates.as_bytes())).await?;
                known = found.stdout.lines().map(String::from).collect();
                say!("cloned the repo from its remote");
            } else {
                say!("the machine can't clone the repo, uploading it with its history");
            }
            let history = self.locally(move |s| s.history(&known)).await?;
            self.done(machine, "history", Input::File(history.archive.path())).await?;
        }
        let (files, deleted) = self.locally(Source::changes).await?;
        if !files.is_empty() {
            let number = count(files.len(), "file");
            let archive = self.locally(move |s| s.archive(&files)).await?;
            let size = archive.as_file().metadata()?.len();
            say!("uploading {number} ({} compressed)", bytes(size));
            self.done(machine, "files", Input::File(archive.path())).await?;
        }
        if !deleted.is_empty() {
            let list = git::join_nul(deleted.iter().map(|p| p.as_path()));
            self.done(machine, "delete", Input::Bytes(&list)).await?;
        }
        self.done(machine, "synced", NOTHING).await?;
        Ok(())
    }

    /// Lets the machine clone the repo: first without credentials, then with the user's own.
    async fn clone_remote(&self, machine: &Machine) -> Result<bool> {
        let root = self.source()?.root.clone();
        let Some(remote) = git::remote_url(&root).and_then(|url| git::parse_remote(&url)) else {
            return Ok(false);
        };
        if self.try_clone(machine, &git::anonymous_way(&remote)).await? {
            return Ok(true);
        }
        match self.locally(move |s| Ok(git::private_way(&s.root, &remote))).await? {
            Some(way) => self.try_clone(machine, &way).await,
            None => Ok(false),
        }
    }

    async fn try_clone(&self, machine: &Machine, way: &CloneWay) -> Result<bool> {
        let lines = [&way.url, &way.user, &way.password, &way.ssh, &way.known_hosts];
        if lines[..4].iter().any(|l| l.contains('\n')) {
            return Ok(false);
        }
        let stdin = lines.map(String::as_str).join("\n");
        // The agent is lent for this one command only.
        let _agent = match std::env::var_os("SSH_AUTH_SOCK").filter(|_| !way.ssh.is_empty()) {
            Some(path) => Some(self.session(machine).await?.lend_agent(path.into())),
            None => None,
        };
        let cloned = self.call(machine, "clone", Input::Bytes(stdin.as_bytes())).await?;
        Ok(cloned.code == 0)
    }

    /// Downloads the results as an archive, if there are any.
    async fn fetch_results(&self, machine: &Machine) -> Result<Option<std::fs::File>> {
        let changed = tempfile::NamedTempFile::new()?;
        self.fetch(machine, "changed", NOTHING, changed.as_file()).await?;
        let changed = git::paths(&std::fs::read(changed.path())?).collect();
        let download = self.args.download.clone();
        let (wanted, unmatched) = self.locally(move |s| s.results(changed, &download)).await?;
        for pattern in unmatched {
            say!("warning: --download {pattern} matches no changed file");
        }
        if wanted.is_empty() {
            return Ok(None);
        }
        let list = git::join_nul(wanted.iter().map(|p| p.as_path()));
        let archive = tempfile::NamedTempFile::new()?;
        self.fetch(machine, "collect", Input::Bytes(&list), archive.as_file()).await?;
        Ok(Some(archive.reopen()?))
    }

    /// Brings the results back into the local folder. Only the download is limited in time.
    async fn bring_back(&self, machine: &Machine, end: Instant) -> Result<()> {
        let limit = (end + RESULTS_ALLOWANCE).into();
        let archive = tokio::time::timeout_at(limit, self.fetch_results(machine))
            .await
            .map_err(|_| anyhow!("it took too long"))??;
        let Some(archive) = archive else { return Ok(()) };
        let applied = self.locally(move |s| s.apply(archive)).await?;
        say!("results: {} written", count(applied.written, "file"));
        for (path, beside) in &applied.conflicts {
            say!(
                "{} changed here too, the job's version is in {}",
                path.display(),
                beside.display()
            );
        }
        for path in &applied.skipped {
            say!("warning: couldn't write {}: a link or file is in the way", path.display());
        }
        Ok(())
    }

    /// Runs the machine script and writes its output into a file.
    async fn fetch(
        &self,
        machine: &Machine,
        command: &str,
        stdin: Input<'_>,
        mut file: &std::fs::File,
    ) -> Result<()> {
        loop {
            file.set_len(0)?;
            file.rewind()?;
            let session = self.session(machine).await?;
            let (mut errors, mut local_error) = (Vec::new(), None);
            let result = session
                .exec(&script(command), stdin, async |stream, data| {
                    match stream {
                        Stream::Stdout => {
                            if let Err(e) = file.write_all(data) {
                                local_error = Some(e);
                                bail!("stop");
                            }
                        }
                        Stream::Stderr => errors.extend_from_slice(data),
                    }
                    Ok(())
                })
                .await;
            if let Some(e) = local_error {
                return Err(e.into());
            }
            match result {
                Ok(0) => return Ok(()),
                Ok(_) => bail!("{command}: {}", String::from_utf8_lossy(&errors).trim()),
                Err(_) => sleep(Duration::from_millis(500)).await,
            }
        }
    }

    /// Like `call`, but any other exit code than 0 is an error.
    async fn done(&self, machine: &Machine, command: &str, stdin: Input<'_>) -> Result<Called> {
        let called = self.call(machine, command, stdin).await?;
        if called.code != 0 {
            bail!(
                "couldn't prepare the files on the machine ({command}): {}",
                called.stderr.trim()
            );
        }
        Ok(called)
    }

    /// Passes the job's output on. After a lost connection it continues where it stopped.
    async fn stream_output(&self, machine: &Machine) -> Result<()> {
        // Written by a thread of its own: if the reader is slow, for example a pager, the
        // watchdog, the timeout and Ctrl-C must keep working.
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<(Stream, Vec<u8>)>(64);
        let writer = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            while let Some((stream, data)) = receiver.blocking_recv() {
                match stream {
                    Stream::Stdout => {
                        let mut out = std::io::stdout().lock();
                        out.write_all(&data)?;
                        out.flush()?;
                    }
                    Stream::Stderr => std::io::stderr().write_all(&data)?,
                }
            }
            Ok(())
        });
        let result = self.receive_output(machine, &sender).await;
        drop(sender);
        writer.await?.context("couldn't write the output")?;
        result
    }

    async fn receive_output(
        &self,
        machine: &Machine,
        sender: &tokio::sync::mpsc::Sender<(Stream, Vec<u8>)>,
    ) -> Result<()> {
        // Bytes passed on so far. The machine always repeats the output from the beginning.
        let (mut out_done, mut err_done) = (0usize, 0usize);
        loop {
            let session = self.session(machine).await?;
            let (mut out_seen, mut err_seen) = (0, 0);
            let result = session
                .exec(&script("output"), NOTHING, async |stream, data| {
                    let (seen, done) = match stream {
                        Stream::Stdout => (&mut out_seen, &mut out_done),
                        Stream::Stderr => (&mut err_seen, &mut err_done),
                    };
                    let new = data[(*done - *seen).min(data.len())..].to_vec();
                    *seen += data.len();
                    *done = (*done).max(*seen);
                    if !new.is_empty() {
                        sender.send((stream, new)).await?;
                    }
                    Ok(())
                })
                .await;
            match result {
                Ok(0) => return Ok(()),
                Ok(code) => bail!("couldn't read the job's output (code {code})"),
                // The writer stopped, and reports why.
                Err(_) if sender.is_closed() => return Ok(()),
                Err(_) => sleep(Duration::from_millis(500)).await,
            }
        }
    }

    /// Keeps the machine's watchdog from running out. Returns only when the machine is lost.
    async fn keep_alive(&self, machine: &Machine) -> anyhow::Error {
        let interval = self.settings.reset_interval;
        let start = Instant::now();
        loop {
            if let Ok(Err(e)) = timeout(interval, self.reset_watchdog(machine)).await {
                return e;
            }
            // Until the first contact, the machine has its longer startup countdown. The first
            // contact can also be the reset in `use_machine`.
            let (last_answer, limit) = match *lock(&self.last_reset) {
                Some(at) => (at, self.settings.countdown),
                None => (start, self.longest_countdown()),
            };
            if last_answer.elapsed() >= limit {
                return anyhow!("the machine hasn't answered for {}s", limit.as_secs());
            }
            sleep(interval.min(limit.saturating_sub(last_answer.elapsed()))).await;
        }
    }

    async fn reset_watchdog(&self, machine: &Machine) -> Result<()> {
        let seconds = self.settings.countdown.as_secs();
        let r = self.call(machine, &format!("reset-watchdog {seconds}"), NOTHING).await?;
        if r.code != 0 {
            bail!("couldn't reset the machine's watchdog: {}", r.stderr.trim());
        }
        *lock(&self.last_reset) = Some(Instant::now());
        Ok(())
    }

    /// Runs the machine script, and repeats it if the connection is lost. Only for commands that
    /// can be repeated.
    async fn call(&self, machine: &Machine, command: &str, stdin: Input<'_>) -> Result<Called> {
        loop {
            let session = self.session(machine).await?;
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let result = session
                .exec(&script(command), stdin, async |stream, data| {
                    match stream {
                        Stream::Stdout => stdout.extend_from_slice(data),
                        Stream::Stderr => stderr.extend_from_slice(data),
                    }
                    Ok(())
                })
                .await;
            if let Ok(code) = result {
                let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
                return Ok(Called { code, stdout: text(stdout), stderr: text(stderr) });
            }
            sleep(Duration::from_millis(500)).await;
        }
    }

    /// The open SSH connection, or a new one. Keeps trying until it works or the machine is gone;
    /// `keep_alive` and the timeout limit how long that can take.
    async fn session(&self, machine: &Machine) -> Result<Arc<Session>> {
        let mut current = self.session.lock().await;
        if let Some(s) = current.as_ref().filter(|s| !s.is_closed()) {
            return Ok(s.clone());
        }
        *current = None;
        let reconnecting = self.connected_once.load(Relaxed);
        if reconnecting && !self.lost.swap(true, Relaxed) {
            say!("connection lost, reconnecting");
        }
        let keepalive = (self.settings.reset_interval / 4).max(Duration::from_secs(1));
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            // First, because without it every attempt to connect has to run into its time limit.
            if reconnecting || attempt % 15 == 0 {
                self.follow_ip_change(machine).await;
            }
            // Errors here are temporary: the laptop may be offline.
            let state = self.aws.state(machine.region, &machine.id).await;
            if let Ok(Some((state, ip, reason))) = state {
                if !matches!(state, InstanceStateName::Pending | InstanceStateName::Running) {
                    let reason = reason.unwrap_or_else(|| "no reason given".into());
                    bail!("the machine was shut down: {reason}");
                }
                if let Some(ip) = ip {
                    let port = self.settings.ssh_port;
                    if let Ok(s) = Session::connect(&ip, port, &self.keys, keepalive).await {
                        self.connected_once.store(true, Relaxed);
                        if self.lost.swap(false, Relaxed) {
                            say!("reconnected");
                        }
                        let s = Arc::new(s);
                        *current = Some(s.clone());
                        return Ok(s);
                    }
                }
            }
            sleep(Duration::from_secs(1)).await;
        }
    }

    /// If this computer's public IP address changed, lets the new one through the firewall.
    async fn follow_ip_change(&self, machine: &Machine) {
        let Ok(new) = public_ip(self.settings.ip_url.clone()).await else { return };
        let old = lock(&self.my_ip).clone();
        if new == old {
            return;
        }
        match self.aws.replace_ip(machine.region, &machine.group, &old, &new).await {
            Ok(()) => {
                say!("this computer's IP address changed, firewall updated");
                *lock(&self.my_ip) = new;
            }
            Err(e) => say!("warning: couldn't update the firewall: {e:#}"),
        }
    }

    /// Deletes everything that belongs to this job and checks that the machine is gone.
    async fn clean_up(&self) -> Result<()> {
        let _guard = self.launching.lock().await;
        let machines = lock(&self.machines).clone();
        let regions = lock(&self.regions).clone();
        if regions.is_empty() {
            return Ok(());
        }
        let limit = self.longest_countdown();
        for m in &machines {
            timeout(limit, self.delete(m.region, &m.id))
                .await
                .with_context(|| format!("machine {} in {}", m.id, m.region))?;
        }
        // A launch request can fail on the way back although AWS created the machine.
        for region in &regions {
            let search = async {
                loop {
                    match self.aws.machines_of(region, &self.id).await {
                        Ok(found) if found.is_empty() => return,
                        Ok(found) => {
                            for id in found {
                                self.delete(region, &id).await;
                            }
                        }
                        Err(_) => sleep(POLL).await,
                    }
                }
            };
            timeout(limit, search).await.with_context(|| format!("no answer from {region}"))?;
            // Harmless and free if it fails; the next run tries again.
            if let Err(e) = self.aws.delete_groups_of(region, &self.id).await {
                say!("warning: couldn't delete the job's firewall group: {e:#}");
            }
        }
        for m in &machines {
            let time = m.launched.elapsed().max(Duration::from_secs(60));
            let cost = m.offer.price * time.as_secs_f64() / 3600.0;
            say!(
                "machine deleted. {} for {}: about ${cost:.4}, plus disk and IP address",
                m.offer.instance_type,
                humantime::format_duration(Duration::from_secs(m.launched.elapsed().as_secs())),
            );
        }
        Ok(())
    }

    /// Terminates a machine and waits until AWS confirms it. Repeats after errors.
    async fn delete(&self, region: &str, id: &str) {
        let mut reported = false;
        let mut requested = false;
        let mut unknown_since = None;
        loop {
            let step = async {
                if !requested {
                    self.aws.terminate(region, id).await?;
                }
                self.aws.state(region, id).await
            };
            match step.await {
                Ok(Some((InstanceStateName::Terminated, ..))) => return,
                // AWS can take a moment to know a new machine, so this alone proves nothing.
                Ok(None) => {
                    let since = *unknown_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_secs(30) {
                        return;
                    }
                }
                Ok(Some((InstanceStateName::ShuttingDown, ..))) => requested = true,
                Ok(_) => {}
                Err(e) => {
                    if !reported {
                        say!("warning: couldn't delete the machine yet, trying again: {e:#}");
                        reported = true;
                    }
                }
            }
            sleep(POLL).await;
        }
    }
}

struct Called {
    code: u32,
    stdout: String,
    stderr: String,
}

fn script(command: &str) -> String {
    format!("sudo --preserve-env=SSH_AUTH_SOCK /usr/local/bin/cloudlift-machine {command}")
}

fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

fn bytes(n: u64) -> String {
    match n {
        0..1_000_000 => format!("{} KB", n.div_ceil(1000)),
        1_000_000..1_000_000_000 => format!("{:.1} MB", n as f64 / 1e6),
        _ => format!("{:.1} GB", n as f64 / 1e9),
    }
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_survives_the_shell() {
        let nasty = "a'b $(c) \"d\"";
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", quote(nasty))])
            .output()
            .unwrap();
        assert_eq!(out.stdout, nasty.as_bytes());
    }
}

# cloudlift design

Status: in development. See [What works so far](#what-works-so-far).

Statements without a marker are decided. Two markers show what is not:

- **(proposed)**: suggested and not objected to, but never explicitly confirmed.
- **(unverified)**: believed to be true, but nobody has tested it.

Points that still need a decision are listed under [Open questions](#open-questions).

## What it does

cloudlift runs a compute-heavy command on a cheap, short-lived cloud machine as if it were local. Files go up, output streams live, results come back, and the machine is deleted.

```
cloudlift run [options] -- <command>
```

`run` is an explicit subcommand so that more commands can be added later. Besides `help` and `version`, it is the only command in v1. A `ps` command was considered and dropped.

## What works so far

Everything in v1 is built:

- choosing and launching the cheapest spot machine, with the next cheapest as fallback
- live output, exit code, `--env`, `--image` and the timeout
- all three cleanup layers, including reconnecting after a dropout or a change of IP address
- file sync for plain folders and git repos: `--workdir`, `--upload`, `--download` and results
- git credentials for private repos, over HTTPS and SSH

These were also confirmed on real AWS: cloning a private repo over HTTPS, ARM machines, falling back to the next machine when there is no capacity, and that two parallel jobs in the same network can't reach each other. Cloning over SSH was tested with virtual machines only.

## Requirements

1. When a job finishes or times out, no instance may be left over.
2. Jobs must not be able to reach other AWS resources, for example through AWS keys leaked on the machine. This is about credentials that cloudlift or the machine would bring along, not about the contents of the user's own files.
3. Jobs must not be able to reach each other.
4. Whatever the user passes explicitly is allowed, including secrets and AWS keys.
5. Other cloud providers must be possible later. v1 supports AWS spot instances only.

There is one accepted gap in the first requirement, described under [No machine left over](#no-machine-left-over).

## Prerequisites

- `git` installed locally.
- An AWS account of the type "advanced". Accounts from AWS's new project-based sign-up don't work as they are: AWS's [policies for projects](https://docs.aws.amazon.com/accounts/latest/reference/scps-and-rcps-for-projects.html) block spot machines and limit each project to one assigned region. After activating advanced features, a region policy (`RegionFloor`) can still block the other regions until the user edits it.
- AWS credentials for that account. cloudlift uses the AWS profile `cloudlift` if it exists. `AWS_PROFILE` and access keys in the environment take precedence over it, and without that profile the usual AWS lookup applies. Missing or unusable credentials are reported once, before anything else happens.
- Optional: the regions eu-south-1 and eu-south-2 enabled once in the account. They are disabled by default. Without them, cloudlift has fewer regions to choose from.
- A spot quota large enough for several machines at once. It applies per region.

## Options

| Option | Default | Meaning |
| --- | --- | --- |
| `--vcpu <n>` | 2 | Minimum number of vCPUs, not physical cores. |
| `--memory <GB>` | 4 | Minimum memory. The smallest current non-burstable types with 2 vCPUs have 4 GB. Some old types have slightly less, but were not cheaper than the best offers elsewhere when checked. |
| `--arch x86\|arm` | `x86` | CPU architecture. |
| `--instance <type>` | none | Exact instance type. Cannot be combined with `--vcpu`, `--memory` or `--arch`. |
| `--disk <GB>` | 50 | Disk size, at least 30. |
| `--image <image>` | `ubuntu:latest` | Any Linux Docker image. |
| `--timeout <duration>` | `30m` | Time limit from launch: covers startup, upload and the command. At most 7 days. See [Timeout and exit codes](#timeout-and-exit-codes). |
| `--workdir <path>` | current folder | Folder to sync and run in. |
| `--env VAR=VALUE`, `--env VAR` | none | Environment variable for the job. Repeatable. |
| `--upload <pattern>` | none | Adds gitignored files to the upload. Repeatable. |
| `--download <pattern>` | none | Adds gitignored files to the results. Repeatable. |

- **Machine size:** older machine generations are allowed, because they can be the cheapest match.
- **Command:** several arguments run exactly as typed, without a shell. A single quoted argument that contains spaces or characters such as `&&`, `|` or `$` runs through `sh`, for example `cloudlift run -- 'make && make test'`. The command replaces the image's entrypoint.
- **Image:** `ubuntu:latest` is the current long-term release. It contains almost no tools, so real jobs usually need their own image. cloudlift prints the exact image used, because a tag like `latest` changes over time.
- **Environment:** `--env VAR` takes the value from the local shell and is an error if the variable isn't set there. cloudlift checks this before it launches a machine. Values are never printed. AWS keys are not blocked here, because passing one is an explicit choice (requirement 4).
- **Patterns:** `--upload` and `--download` use gitignore-style patterns and are independent of each other. A pattern that matches nothing causes a warning.

## Flow of a run

1. **Clean up old machines.** A background thread looks in all allowed regions for cloudlift's own machines that are past their deadline and terminates them. It runs in the background so that it doesn't delay the start. A failure is only a warning. If the job ends first, cloudlift waits briefly for the cleanup.
2. **Choose a machine.** cloudlift gets current spot prices from the official AWS API (`DescribeSpotPriceHistory`) and takes the cheapest match across the allowed regions. If there is no capacity, it tries the next cheapest. To save time, it only asks AWS for types with up to four times the requested vCPUs, and for all larger ones if none of those match. All regions are asked in parallel. If a region can't be reached, cloudlift asks it once more, in addition to the AWS library's own three attempts, and then skips it with a warning. This can delay the start by several seconds, but skipping a cheap region can more than double the price.
3. **Print the choice:** only the selected machine and its price.
4. **Launch.** One launch request contains everything: type, disk, firewall, a `cloudlift` tag with the deadline, shutdown behaviour "terminate", and the cloud-init startup instructions. The machine therefore never exists without its tag and its watchdog instructions.
5. **Prepare.** cloudlift connects by SSH, then prepares the code and pulls the image in parallel.
6. **Run.** The command runs in the container with live stdout and stderr. Its exit code is passed through.
7. **Finish.** cloudlift fetches the results, terminates the machine and verifies that it is gone. At the end it prints a price summary.

On real AWS, a command in `ubuntu:latest` started about 38 seconds after `cloudlift run`, and so did one in a small repo with uncommitted changes: about 13 to 16 seconds until the launch, most of it for the price lookup, 14 until SSH was ready, and the rest for files, image and container. Large images and uploads take longer.

### Timeout and exit codes

One timeout covers everything from launch to the end of the command. This makes the deadline known at launch, so it never has to be extended:

```
deadline = launch + timeout + 10 minutes
```

The 10 minutes are a fixed allowance for fetching results. Without it, a job that hits the timeout would have no time left to return anything.

| End of the job | Results | Exit code |
| --- | --- | --- |
| Command finishes | fetched | the command's own |
| Timeout | partial results fetched | 124, as with the `timeout` command |
| Ctrl-C | not fetched, the machine is deleted right away | 130 |
| cloudlift itself fails | none | 125, as with `docker run` |

Accepted downsides: a slow upload leaves less time for the command, and results that take longer than the allowance are lost.

### Regions and machine types

The allowed regions are all AWS regions in the EU: eu-central-1, eu-north-1, eu-south-1, eu-south-2, eu-west-1 and eu-west-3. cloudlift uses only those that are enabled in the account. An organization policy can block a region that AWS lists as enabled, so cloudlift skips regions that deny access and prints a warning.

- They keep code in the EU. eu-west-2 (London) and eu-central-2 (Zurich) are left out because they are not in the EU.
- Spot prices change, so cloudlift doesn't rely on a fixed list of cheap regions. More regions also mean more chances to find free capacity.

Burstable and "flex" types are excluded because they can be throttled, which is wrong for compute-heavy work.

### Spot interruption

For now, an interruption is reported as an error and the job is lost. The handling below is deferred.

- **First interruption, within the first hour:** cloudlift restarts the job once from scratch, on the cheapest available option and with a fresh timeout and deadline. AWS doesn't charge for the instance time in this case.
- **Second interruption, or one after the first hour:** the job is reported as interrupted. Before that, cloudlift tries to fetch partial results during the two-minute notice.

## File sync

The sync happens on the machine, in `/work`. That folder is bind-mounted into the container at the same path, so the image needs neither git nor SSH.

### Upload

- **Repo with a remote, public or private:** the machine clones from the remote, which saves uploading what is already there. cloudlift then recreates the local repo faithfully, because jobs may need real history:
  - full history
  - unpushed commits as real commits, with the same commit IDs
  - uncommitted changes and untracked files on top
  - deletions applied
  - branches, tags and remotes as they are locally, without passwords in the remote addresses
  - what is staged is not preserved: those changes arrive as uncommitted ones
- **Clone not possible:** if the clone fails, for example because the git server is only reachable through a VPN, or the repo has no remote, cloudlift uploads the repo with its full history from the laptop. The rest works the same way.
- **Subfolder of a repo:** cloudlift syncs the whole repo and runs the command in that subfolder, because builds often need files from elsewhere in the repo.
- **Submodules and repos inside the folder:** their files are uploaded, but not their history.
- **No repo:** cloudlift uploads the folder without gitignored files.
- **No scan for secrets:** cloudlift doesn't search the files for AWS keys. What is in the user's folder is the user's choice.

### Git credentials for private repos

The machine first tries to clone without credentials. Only if that fails, it uses the user's local git credentials, and only for the clone. The clone finishes before the job starts, so the job never sees them.

- **SSH remotes:** cloudlift forwards the local SSH agent during the clone. The key never leaves the laptop. The machine accepts only the git server's key that the laptop already knows. Without an agent or a known key, cloudlift uploads the repo instead.
- **HTTPS remotes:** cloudlift asks the local git for the token, without prompting the user, and passes it to the clone through the SSH connection. It is kept in memory and never written to the machine's disk.

Remaining risk: an HTTPS token, which often covers all of the user's repos, is briefly on the machine.

### Results

- New and changed files come back. A local file that the user didn't touch during the run is updated in place. Gitignored ones come back only with `--download`.
- Local files are never deleted.
- A file the user edited in the meantime is never overwritten. The job's version is saved next to it, as `name.cloudlift`. The same applies to files the user created or deleted in the meantime.
- Deletions and commits that the job makes stay on the machine. Files it changed come back, but nothing inside `.git` does.
- If fetching the results fails after a successful command, the exit code is 125.

### Transfer format

Files travel as compressed tar archives over SSH. rsync would add nothing, because the machine always starts empty.

## No machine left over

Three layers make sure that machines disappear:

1. **cloudlift itself.** It terminates the machine when the job ends, times out or the user presses Ctrl-C, and verifies it. This also covers a frozen machine while the laptop is connected to the internet: after 5 minutes without an answer, cloudlift terminates it through the AWS API.
2. **A watchdog on the machine.** This is a countdown to shutdown, and shutdown means termination, including the disk.
   - It starts in `bootcmd`, cloud-init's earliest step, so it needs nothing from the laptop.
   - It starts at 10 minutes. Once connected, cloudlift resets it to 5 minutes, every minute.
   - If the resets stop because the laptop crashed, sleeps or is offline, the machine shuts down.
   - After a short dropout, cloudlift reconnects and the job continues, also when the laptop's [IP address changed](#change-of-ip-address).
3. **The next run.** The next `cloudlift run` removes machines past their deadline. This is only needed when the machine is frozen or its watchdog was stopped, **and** the laptop failed too.

A spike on real AWS confirmed the watchdog, with one spot machine each from two Amazon Linux images:

- A systemd timer started in `bootcmd` was active about 5 to 8 seconds after the kernel started. Resetting it over SSH also worked.
- When it ran out, both machines shut themselves down. AWS reported them as terminated, and their disks were gone seconds later.
- On one machine, AWS reported the shutdown only about 90 seconds after the countdown ended. systemd timers may fire up to a minute late by default, and slow services can delay a shutdown. So the timer now uses `AccuracySec=1s`, and the machine powers off at once without stopping services first.

The containers' memory limit is slightly below the machine's total, also for containers the job starts itself. A job then can't easily freeze the machine.

### Accepted limits

- After the double failure in layer 3, the machine stays until the next `cloudlift run`.
- If the laptop loses contact for longer than the countdown, the job and its results are lost.

### Rejected alternatives

- **A reaper Lambda** with a setup command.
- **A local daemon.** It could become the basis for detach/attach later.

## Security

| Measure | Why |
| --- | --- |
| No IAM role on the machine, and cloudlift sends no AWS credentials of its own | There is nothing to leak. The machine needs none, because it deletes itself by shutting down. |
| The metadata service is blocked for the job's container | The job has no need for it. |
| An own isolated network per region instead of the account's default network | Jobs are separated from other resources in the account. It is created automatically on first use, so no setup command is needed. |
| Firewall allows only incoming SSH from the laptop's current IP | Jobs can't reach each other on private or public addresses. |
| Own firewall rules per job | Parallel runs don't affect each other when a rule changes. |
| One-time SSH key per job, kept in memory only | No key remains on the laptop's disk or works for another job. |
| Git credentials are used only for the clone, before the job starts | The job can't read them. See [Git credentials](#git-credentials-for-private-repos). |
| Host key of the machine generated per job | cloudlift can verify that it is connected to the right machine. |

Outgoing internet access is allowed. The machine needs a public IPv4 address, because github.com and ghcr.io had no IPv6 address when checked.

### Change of IP address

The laptop's IP address can change during a job, for example when it switches to another Wi-Fi. The firewall belongs to AWS and not to the machine, so cloudlift can update it through the AWS API from any address:

1. The SSH connection drops. The job keeps running on the machine.
2. cloudlift looks up its new public IP address.
3. It replaces the old address in the job's firewall rule.
4. It reconnects.

This has to happen before the watchdog's countdown of up to 5 minutes runs out.

### Docker access

Docker is always available to jobs; the image must contain the `docker` command. Containers that the job starts share the memory limit, which was confirmed on real AWS. Docker access gives a job control over its whole machine, including the watchdog and the metadata service. In the spike, a hop limit of 1 blocked the metadata service for a normal container, but not for one started with `--network host`.

That is accepted: the machine is single-use, holds no AWS credentials unless the user passed some, and the firewall sits outside it.

## Technology

- **Local:** one Rust binary. The only other requirement is `git`. SSH comes from a library (`russh`), archives use `tar` and `zstd`, and AWS calls use the official AWS SDK for Rust.
- **Version:** `version` and `help`, also written `--version` and `--help`, show the git commit that the binary was built from, and `modified` if its sources had uncommitted changes.
- **On the machine:** Linux with Docker, driven by a small shell script. git runs from a small container (`alpine/git`, fixed to one version), because the machine image doesn't contain it. On real AWS, pulling it took about 4 seconds and installing git about 25. There is no agent of our own.
- **Machine image:** Amazon's ECS-optimized image of Amazon Linux 2023, because it already contains Docker. In the spike, installing Docker and git on the standard image took about a minute.
- **No S3:** everything goes directly between laptop and machine.

## Testing

The suite tests user-visible behaviour: it runs the real binary and checks output, exit code, files and leftover machines. Every test ends by checking that no machine is left.

1. **Fast tests.** `winterbaume`, a Rust AWS mock, is used as a library inside our own test helper. The helper supplies spot prices, because winterbaume returns none, and triggers "no capacity" and interruptions.
2. **Machine tests.** The same helper starts a real QEMU virtual machine on launch, from Amazon's published Linux image with real cloud-init.
   - It deletes the VM on terminate, and reports it as terminated when it powers off.
   - Pausing the VM simulates a frozen machine.
   - Countdowns are shortened.
   - At most two VMs run at once, with about 2 GB each.
3. **Real AWS tests.** A few tests, started by hand, cover what a fake can't prove: the firewall between jobs, permissions, quotas, actual deletion of machine and disk, and ARM.

A local spike with a small helper confirmed that winterbaume and QEMU work together: "no capacity", launch, SSH with a verified host key, a frozen machine deleted through the API, and a machine that shut itself down and was reported as terminated. It showed what the helper has to do:

- **Act as an HTTP server.** The real binary is a separate process, so the helper passes its requests on to the winterbaume library. cloudlift needs settings for the AWS address and the SSH port in tests.
- **Fill winterbaume's gaps.** Besides returning no spot prices, it ignores the startup instructions and returns no public IP address.
- **Allow for build time.** The first build of the helper took about five minutes.

winterbaume is young, so `moto` in server mode stays the fallback if it falls short.

Rejected:

- **Floci:** needs privileged containers and has a less realistic boot.
- **LocalStack:** real machines only in paid plans.
- **Writing a complete fake.**

### Suggested first step

Turn the watchdog spike into the first permanent machine test. Cleanup tests come first, because cleanup is the most important requirement.

## Open questions

None at the moment.

## Not in v1

- Detach/attach
- Windows and macOS machines. macOS on AWS needs a dedicated host with a 24-hour minimum, so GitHub Actions runners were suggested for it later.
- Other cloud providers
- A build cache between jobs
- Restarting after a spot interruption, and fetching partial results before it. See [Spot interruption](#spot-interruption).
- Keeping the laptop awake while a job runs. Until then, a laptop that sleeps longer than the watchdog's countdown loses the job. On Linux, a systemd-logind sleep lock is a possible way to do it (unverified).

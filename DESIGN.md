# cloudlift design

Status: concept. Nothing is implemented yet.

Statements without a marker are decided. Two markers show what is not:

- **(proposed)**: suggested and not objected to, but never explicitly confirmed.
- **(unverified)**: believed to be true, but nobody has tested it.

Points that still need a decision are listed under [Open questions](#open-questions).

## What it does

cloudlift runs a compute-heavy command on a cheap, short-lived cloud machine as if it were local. Files go up, output streams live, results come back, and the machine is deleted.

```
cloudlift run [options] -- <command>
```

`run` is an explicit subcommand so that more commands can be added later. It is the only command in v1. A `ps` command was considered and dropped.

## Requirements

1. When a job finishes or times out, no instance may be left over.
2. Jobs must not be able to reach other AWS resources, for example through AWS keys leaked on the machine.
3. Jobs must not be able to reach each other.
4. Whatever the user passes explicitly is allowed, including secrets and AWS keys.
5. Other cloud providers must be possible later. v1 supports AWS spot instances only.

There is one accepted gap in the first requirement, described under [No machine left over](#no-machine-left-over).

## Prerequisites

- `git` installed locally.
- AWS credentials.
- The regions eu-south-2 and eu-south-1 enabled once in the AWS account.
- A spot quota large enough for several machines at once.

## Options

| Option | Default | Meaning |
| --- | --- | --- |
| `--vcpu <n>` | 8 (proposed) | Minimum number of vCPUs, not physical cores. |
| `--memory <GB>` | 16 (proposed) | Minimum memory. |
| `--arch x86\|arm` | `x86` | CPU architecture. |
| `--instance <type>` | none | Exact instance type. Cannot be combined with `--vcpu`, `--memory` or `--arch`. |
| `--disk <GB>` | 50 | Disk size. |
| `--image <image>` | `ubuntu:latest` | Any Linux Docker image. |
| `--timeout <duration>` | `30m` | Time limit for the command only, not for startup or transfer. |
| `--workdir <path>` | current folder | Folder to sync and run in. |
| `--env VAR=VALUE`, `--env VAR` | none | Environment variable for the job. Repeatable. |
| `--upload <pattern>` | none | Adds gitignored files to the upload. Repeatable. |
| `--download <pattern>` | none | Adds gitignored files to the results. Repeatable. |

- **Machine size:** older machine generations are allowed, because they can be the cheapest match.
- **Image:** `ubuntu:latest` is the current long-term release. It contains almost no tools, so real jobs usually need their own image. cloudlift prints the exact image used, because a tag like `latest` changes over time.
- **Environment:** `--env VAR` takes the value from the local shell and is an error if the variable isn't set there (proposed). Values are never printed. AWS keys are not blocked here, because passing one is an explicit choice (requirement 4).
- **Patterns:** `--upload` and `--download` use gitignore-style patterns and are independent of each other. A pattern that matches nothing causes a warning (proposed).

## Flow of a run

1. **Clean up old machines.** A background thread looks in all allowed regions for cloudlift's own machines that are past their deadline and terminates them. It runs in the background so that it doesn't delay the start. A failure is only a warning. If the job ends first, cloudlift waits briefly for the cleanup.
2. **Choose a machine.** cloudlift gets current spot prices from the official AWS API (`DescribeSpotPriceHistory`) and takes the cheapest match across the allowed regions. If there is no capacity, it tries the next cheapest.
3. **Print the choice:** the machine, its price and a few alternatives (proposed).
4. **Launch.** One launch request contains everything: type, disk, firewall, a `cloudlift` tag with the deadline, shutdown behaviour "terminate", and the cloud-init startup instructions. The machine therefore never exists without its tag and its watchdog instructions.
5. **Prepare.** cloudlift connects by SSH, then prepares the code and pulls the image in parallel.
6. **Run.** The command runs in the container with live stdout and stderr. Its exit code is passed through.
7. **Finish.** cloudlift fetches the results, terminates the machine and verifies that it is gone.

Startup is a guess so far: about one minute until the command starts, up to two with large images (unverified).

### Regions and machine types

The allowed regions are eu-north-1, eu-south-2, eu-west-3 and eu-south-1. In a third-party price snapshot they were the cheapest worldwide for x86, and they keep code in the EU.

Burstable and "flex" types are excluded because they can be throttled, which is wrong for compute-heavy work.

### Spot interruption

- **First interruption, within the first hour:** cloudlift restarts the job once from scratch, on the cheapest available option and with a fresh timeout. AWS doesn't charge for the instance time in this case.
- **Second interruption, or one after the first hour:** the job is reported as interrupted. Before that, cloudlift tries to fetch partial results during the two-minute notice.

## File sync

The sync happens on the machine, in `/work`. That folder is bind-mounted into the container at the same path, so the image needs neither git nor SSH.

### Upload

- **Public repo:** the machine clones from the remote, which saves uploading what is already public. cloudlift then recreates the local repo faithfully, because jobs may need real history:
  - full history
  - unpushed commits as real commits, for example through a git bundle
  - uncommitted changes and untracked files on top
  - deletions applied
- **Private repo, or no repo:** cloudlift uploads the folder without gitignored files. How much git history a private repo gets is [not decided](#open-questions).
- **AWS keys in files:** if a file that would be uploaded automatically contains an AWS key, cloudlift stops and names the file. Naming it with `--upload` counts as confirmation. (proposed)

### Results

- New and changed files come back. Gitignored ones come back only with `--download`.
- Local files are never deleted.
- A file the user edited in the meantime is never overwritten. The job's version is saved next to it.

### Transfer format

Files travel as compressed tar archives over SSH. rsync would add nothing, because the machine always starts empty.

## No machine left over

Three layers make sure that machines disappear:

1. **cloudlift itself.** It terminates the machine when the job ends, times out or the user presses Ctrl-C, and verifies it. This also covers a frozen machine while the laptop is connected to the internet: after 5 minutes without an answer, cloudlift terminates it through the AWS API.
2. **A watchdog on the machine.** This is a countdown to shutdown, and shutdown means termination, including the disk.
   - It starts in `bootcmd`, cloud-init's earliest step, so it needs nothing from the laptop.
   - It starts at 10 minutes. Once connected, cloudlift resets it to 5 minutes, every minute.
   - If the resets stop because the laptop crashed, sleeps or is offline, the machine shuts down.
   - After a short dropout, cloudlift reconnects and the job continues.
3. **The next run.** The next `cloudlift run` removes machines past their deadline. This is only needed when the machine is frozen or its watchdog was stopped, **and** the laptop failed too.

Two parts of the watchdog need proof before anyone relies on them:

- Shutdown from inside terminates a *spot* instance together with its disk (unverified). Test this on real AWS.
- A timer started in `bootcmd` works that early in the boot (unverified).

Two measures make failures less likely:

- The containers' memory limit is slightly below the machine's total, also for containers the job starts itself. A job then can't easily freeze the machine.
- cloudlift keeps the laptop from sleeping while a job runs (proposed).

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
| One-time SSH key per job, kept in memory only | No key remains on the laptop's disk or works for another job. |
| Host key of the machine generated per job | cloudlift can verify that it is connected to the right machine. |

Outgoing internet access is allowed. The machine needs a public IPv4 address, because github.com and ghcr.io had no IPv6 address when checked.

### Docker access

Docker is always available to jobs; the image must contain the `docker` command. This gives a job control over its whole machine, including the watchdog and probably the metadata service.

That is accepted: the machine is single-use, holds no AWS credentials unless the user passed some, and the firewall sits outside it.

## Technology

- **Local:** one Rust binary. The only other requirement is `git`. SSH comes from a library (`russh`), archives use `tar` and `zstd`, and AWS calls use the official AWS SDK for Rust.
- **On the machine:** standard Linux with Docker and git, driven by a small shell script. There is no agent of our own.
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

winterbaume and the QEMU helper have not been tried together (unverified). Only winterbaume's source was checked for the needed calls; nothing was run. winterbaume is young, so `moto` in server mode is the fallback if it falls short.

Rejected:

- **Floci:** needs privileged containers and has a less realistic boot.
- **LocalStack:** real machines only in paid plans.
- **Writing a complete fake.**

### Suggested first step

Boot one VM and prove that its watchdog shuts it down. Cleanup tests come first, because cleanup is the most important requirement.

## Open questions

Not decided yet:

1. How much git history should a private repo get on the machine?
2. Which exact AWS machine image is used?

Gaps found while writing this document:

3. **How is the deadline in the tag calculated?** `--timeout` excludes startup and transfer, but the tag is set at launch. If the deadline is too tight, another `cloudlift run` could terminate a machine that is still working. It needs a generous margin, or cloudlift has to extend it during the run.
4. **What happens when the laptop's IP address changes during a job?** The firewall allows only the IP from the start, so reconnecting would fail unless cloudlift updates the rule.
5. **What does the user get after a timeout or Ctrl-C?** It is not defined whether partial results are fetched, or which exit code is returned.

## Not in v1

- Detach/attach
- Windows and macOS machines. macOS on AWS needs a dedicated host with a 24-hour minimum, so GitHub Actions runners were suggested for it later.
- Other cloud providers
- A build cache between jobs

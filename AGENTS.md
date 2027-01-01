# Guidance for coding agents

cloudlift runs a compute-heavy command on a short-lived AWS spot machine as if it were local: files go up, output streams live, results come back, the machine is deleted.

**Status: in development.** DESIGN.md lists what works so far.

## Read first

[DESIGN.md](DESIGN.md) is the source of truth for behaviour, options and the reasons behind them.

- **(proposed)** means never explicitly confirmed, and **(unverified)** means never tested. Keep these markers until the user confirms the point or a test proves it.
- Don't settle an open question or change a decision on your own. Ask the user.
- When a decision changes, update DESIGN.md in the same change.

## Hard rules

- **No machine left over.** Every way out of a run terminates the machine and verifies it: success, failure, timeout, Ctrl-C and errors in cloudlift itself.
- **Tag, shutdown behaviour "terminate" and watchdog are part of the launch request.** Never add them in a later call.
- **Only touch cloudlift's own machines.** Cleanup terminates only machines with the `cloudlift` tag that are past their deadline.
- **No AWS access on the machine.** No IAM role, and never send cloudlift's own AWS credentials. What the user passes explicitly is allowed.
- **Git credentials are for the clone only.** Never write them to the machine's disk, and never let the job see them.
- **Jobs stay isolated.** Incoming traffic is only SSH from the laptop's IP. Never use the account's default network.
- **Secrets stay secret.** Never print `--env` values. Keep the job's SSH key in memory only.
- **Local files are safe.** Never delete them, and never overwrite one the user edited during the run.
- **This repo is public.** No personal details, account IDs, credentials or names of private projects in files, tests or commit messages.
- **Real AWS costs money.** Run tests against it only when the user asks.

## Layout

```
src/run.rs      one run from start to end, including cleanup
src/aws.rs      everything that talks to AWS
src/ssh.rs      the SSH connection and the one-time keys
src/sync.rs     which files go up, and how results come back
src/git.rs      calls to the local git, and credentials for the clone
src/cli.rs      the command line
src/settings.rs fixed values, and overrides for tests
build.rs        puts the git commit into the version
machine/        cloud-init instructions and the shell script for the machine
tests/          tests that run the real binary
tests/support/  the test helper: a fake AWS, git servers and virtual machines
.github/        the checks that run on GitHub
```

Keep AWS-specific code separate from the rest, because other providers may follow.

## Tests

1. **Fast:** `cargo test` runs the real binary against a fake AWS.
2. **Machine:** `cargo test --test machine --test sync -- --ignored` starts real virtual machines. It needs KVM, QEMU, `mkfs.vfat` and `mcopy`. The first run downloads about 1.6 GB and prepares an image in `~/.cache/cloudlift-test`.
3. **Real AWS:** not automated yet.

On GitHub, `.github/workflows/ci.yml` runs clippy, test levels 1 and 2, and a release build for every pull request and every push to `main`. Run `cargo clippy --all-targets -- -D warnings` before you commit: warnings fail there.

The first build takes several minutes and about 4 GB of memory, because the AWS library is large.

Test what the user sees: output, exit code, files and leftover machines. Every test ends by checking that no machine is left. Write cleanup tests first.

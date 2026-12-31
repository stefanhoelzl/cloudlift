# Guidance for coding agents

cloudlift runs a compute-heavy command on a short-lived AWS spot machine as if it were local: files go up, output streams live, results come back, the machine is deleted.

**Status: concept only.** There is no code yet, and no build or test commands. Don't start implementing until the user says so.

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

## Planned layout

Nothing here exists yet, and the names may change:

```
src/        the Rust binary: command line, AWS, SSH, file sync
machine/    cloud-init instructions and the shell script for the machine
tests/      tests that run the real binary, and the test helper
```

Keep AWS-specific code separate from the rest, because other providers may follow.

## Planned test levels

1. **Fast:** the real binary against a mocked AWS (`winterbaume`).
2. **Machine:** the same helper, with real QEMU virtual machines.
3. **Real AWS:** a few tests, started by hand.

Test what the user sees: output, exit code, files and leftover machines. Every test ends by checking that no machine is left. Write cleanup tests first.

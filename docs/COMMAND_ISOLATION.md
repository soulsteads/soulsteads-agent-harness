# Command and tool isolation

Before giving an agent a command tool, choose the boundary your workload
actually needs. The table separates ordinary workspace tools, unconfined
commands and the Linux-only kernel restrictions. Installing Harness does not
enable all command modes, and application-level checks are not a substitute
for OS containment. Use the exact native candidate you intend to deploy when
repeating the verification at the end of this page.

Choose a profile based on what you trust. A command allowlist limits which
invocations the harness offers; it does not make their inputs or dependencies
safe. In particular, trust code that your allowlisted compiler, interpreter or
build system loads. None of the following rows is a qualification for running
untrusted workloads.

| Path or configured mode | Linux | macOS | Boundary |
| --- | --- | --- | --- |
| Built-in workspace file tools | Supported | Supported | Per-tool grants and workspace path checks. Not an OS sandbox and not general isolation from mounts or hard links. |
| Foreground commands and enabled command jobs, `sandbox = "none"` | Supported | Supported | Explicitly unconfined subprocesses use operator privileges, with the configured argv, environment, CWD, approval and resource limits. Use only with trusted tools and inputs. |
| Foreground commands and enabled command jobs, `sandbox = "landlock"` | Requires kernel ABI ≥ 4 | Unavailable; fails closed | Restricts file-content writes and path creation/removal to workspace, valid declared paths and `/dev/null`. By default denies TCP connect/bind. `network = true` does not constrain TCP. Reads and UDP are not confined. ABI ≥ 6 also scopes signals and abstract UNIX socket connections to the same Landlock domain. This is not an isolation boundary for all filesystem metadata, network traffic or process effects. |
| CLI foreground `run_command` with `[trusted_launch]` | x86-64 only, with provisioned delegated IDs and supported helpers | Unavailable | Distinct kernel identity, namespaces and seccomp alongside workspace write confinement. No unisolated fallback. Public host-file reads remain possible. Not available for background jobs, MCP, ACP or A2A. See [prerequisites and limits](OPERATIONS.md#trusted-linux-command-launch). |
| Configured MCP server or plugin subprocesses | Supported as configured | Supported as configured | Separate, trusted processes with their configured authority. Command sandbox settings do not confine them. Tool approval does not prevent their startup or discovery. |

Normal foreground cancellation and command-job owner cleanup terminate the
harness's owned process group, not processes outside that group. This is not
a completeness guarantee following a crash or forcible kill, and says nothing
about effects that already occurred. The ordinary Linux CI package job targets
x86-64; the separate native-release matrix qualifies installed Debian packages
on x86-64 and ARM64 and checksum-verified extracted macOS archives on Intel and
Apple Silicon. Check the specific release run and installed binary hash before
relying on that evidence. Windows is outside this matrix.

### Published v0.2.0 installed-candidate evidence

The [v0.2.0](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.2.0)
release was assembled from commit `726f4c2` by the
[successful four-platform native-release run](https://github.com/soulsteads/soulsteads-agent-harness/actions/runs/50695531837).
Each package job executed the same disposable loopback isolation fixture
against the installed or archive-extracted CLI. The job logs record the
following actual runtime and binary SHA-256 values:

| Installed candidate | Runtime result | Binary SHA-256 |
| --- | --- | --- |
| [Linux x86-64](https://github.com/soulsteads/soulsteads-agent-harness/actions/runs/50695531837/job/156432320772) | Landlock ABI 8; owned subprocess cleanup passed | `1b6f9b9d006550527e1b72c2191c52512147366bc0c0defc2e10dcf3be57da98` |
| [Linux ARM64](https://github.com/soulsteads/soulsteads-agent-harness/actions/runs/50695531837/job/156432320850) | Landlock ABI 8; owned subprocess cleanup passed | `8500b07b73b70664f27e94aeb6192835b3b6b711d6258e078fd10196c91d3da9` |
| [macOS Intel](https://github.com/soulsteads/soulsteads-agent-harness/actions/runs/50695531837/job/156432320861) | Explicit unavailable Landlock mode refused before provider contact; owned subprocess cleanup passed in the supported unconfined mode | `f97389fe52c610a0f99cd5958eb34fc72facfbae5141ba73cfe1c68e64d0ca90` |
| [macOS Apple Silicon](https://github.com/soulsteads/soulsteads-agent-harness/actions/runs/50695531837/job/156432320460) | Explicit unavailable Landlock mode refused before provider contact; owned subprocess cleanup passed in the supported unconfined mode | `b711187729eb30ff83b32195511ebe1eecfd4a48f5873cc3f75f5b08e63ea9da` |

The separate [release verification job](https://github.com/soulsteads/soulsteads-agent-harness/actions/runs/50701198256/job/156450252896)
passed the exact published tag, asset names and hashes. These are
qualification results for those v0.2.0 bytes and the tested host modes, not
for a subsequent main-branch build. They are not a claim that untrusted
workloads, the optional trusted launcher, crash recovery, or all process and
network effects are isolated. The next release needs its own qualification.

## Verify the candidate you will run

Use your candidate from its intended location, not an unrelated copy on
`PATH`:

```sh
/path/to/soulsteads-harness --version
/path/to/soulsteads-harness --config /path/to/agent.toml capabilities
python3 -B tests/fixtures/command_isolation.py /path/to/soulsteads-harness
```

In `capabilities`, read the configured mode and live Linux ABI under
`commands.sandbox` and `commands.landlock_abi`; the top-level `sandbox`
field describes workspace tools rather than the command profile. Missing
or older Linux Landlock support and macOS must refuse the explicit mode,
not fall back to `none`.

The fixture uses a synthetic HTTP model on loopback and only creates
disposable files and processes. It prints the exact executed binary path,
version, SHA-256, host OS and architecture, runtime Landlock ABI, and checks
observed. The Linux positive case expects allowed workspace and declared
writes, a denied write to a separate fixture directory, and denied TCP unless
explicitly enabled. An explicit unconfined profile provides comparison
controls. The runnable profiles exercise ordinary subprocess cancellation
with a parent and a child; on macOS or unsupported Linux, requesting
Landlock must fail before even contacting the fixture provider. Neither passing
that control nor a source build certifies a later macOS release binary.

This fixture does not certify the optional trusted launcher, command jobs,
external tools, crash recovery, or isolation against untrusted workloads.
For a host provisioned with delegated IDs, run the separate
[trusted launcher fixture](../tests/fixtures/trusted_launch.py).

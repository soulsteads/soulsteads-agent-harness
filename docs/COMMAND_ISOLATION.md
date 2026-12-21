# Command and tool isolation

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
about effects that already occurred. The packaged Linux CI target is x86-64.
The native arm64 macOS package workflow runs the isolation fixture against
the checksum-verified archive's extracted CLI, not the debug binary. Check
the specific package-smoke result and binary hash before relying on it.
Windows is outside this matrix.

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

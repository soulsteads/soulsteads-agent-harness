# Contributing to Agent Harness

You’re welcome here. You don’t need to know the whole codebase or write code to help: a clear bug report, a tested example, or a documentation correction is enough.

## A good first contribution

Improve a first-run example or add a focused test for a tool grant, a session handoff, or what should happen after a restart. You do not need a paid model account to contribute a fixture.

Start with the [source walkthrough](docs/START-HERE.md) and [qualification notes](docs/QUALIFICATION.md). Use disposable workspaces and scripted providers when possible.

If you’re not sure where to start, open an [issue](https://github.com/soulsteads/soulsteads-agent-harness/issues) with what you tried and what you’d like to change. For a small, obvious fix, it’s fine to open a pull request directly. For a larger design or behavior change, start a discussion in an issue before investing a lot of time.

## Send a pull request

1. Fork the repository and create a branch from `main`.
2. Keep the change focused. Include a test or docs update where it will help the next person.
3. Open a PR against `main`. Say what changed, why, and what you verified. Link the issue if there is one. A draft PR is fine, especially if you want feedback early.

For recovery changes, say what was recorded or verified and what stayed unknown. A model saying it finished is not proof that a file changed or a task passed.

For a bug report or a PR that fixes behavior, include:

- The exact version or commit and platform you tested.
- The smallest reproducible steps using disposable data.
- The actual result and the expected result.
- Which checks you ran and any relevant limits on the evidence.

Don’t post access tokens, private logs, or security-sensitive reproductions in a public issue; ask a maintainer how to share them privately.

## Check your change locally

Run `./validate.sh` before requesting review. Include the results and any
skipped checks in your PR. GitHub runs a short Linux check on pull requests.
Dispatch full platform and packaging workflows for release candidates.

From the repository root, run:

```sh
cargo fmt --all -- --check
cargo test --locked -- --test-threads=1
```

You don’t need to run the whole CI matrix for a first PR. If you couldn’t run a relevant check, just say which one and why. See the [CI workflow](.github/workflows/linux-amd64.yml) for the full setup. Contributions follow the repository’s [license](LICENSE).

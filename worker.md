# Read this first (agents and subagents)

This file is the shared starting point for every agent and subagent working on
SparkDown. Rules for the repository live in [docs/rules.md](docs/rules.md)
(coming from a parallel pull request; if the link does not open yet, it is not
merged). When this file and `docs/rules.md` differ, follow `docs/rules.md`.

## Release ledger

- The ledger is [docs/release-ledger.tsv](docs/release-ledger.tsv): append-only,
  columns `date`, `actor`, `decision`, `evidence`. Details:
  [docs/release-ledger.md](docs/release-ledger.md).
- Append a row with
  `python3 scripts/ledger-append.py --actor <name> --decision "<one line>" --evidence "<links or SHAs>"`.
  Never edit or delete earlier rows; add a new row that corrects an old one.
- Log decisions and checkpoints, not every action: a ship decision, a gate or
  verifier result, a release, a merge that goes in the next release, a blocker.
- CI fails a pull request that changes or removes an earlier ledger line.

## Label queue: pending-release

The GitHub label `pending-release` is the queue of work for the next release.

1. An item merged to main that should go in the next release gets the label
   (on its pull request or issue).
2. Before a release, list the queue:
   `gh pr list --label pending-release --state merged` and
   `gh issue list --label pending-release`.
3. When the release is published, remove the label from the items it shipped
   and add a ledger row for the release.

## Build environment and load caps

- Build environment on the box: `source /workspace/build-env/env.sh` (Rust and
  the library paths for the Debian sysroot).
- Load caps: `CARGO_BUILD_JOBS=2`, run heavy commands with `nice -n 19`, and
  run vitest with `--maxWorkers=2`.

## Checks that run around a release

| Check | What it is | Where |
|---|---|---|
| Gate | full check of one commit from a fresh clone, prints a PASS/FAIL table (`gate.sh <sha> <ver>`). The box copy was deleted on Dec 9, 2026; it is not in this repository | box |
| verify-sparkdown | scripted UI journeys, one per past regression; in progress (pull request #275) | `.cursor/skills/verify-sparkdown` when merged |
| Post-release verifier | after each publish: latest release, assets, signatures, SHA256SUMS, latest.json, site, Homebrew cask | `scripts/verify-release.py`, `.github/workflows/verify-release.yml`, [docs/verify-release.md](docs/verify-release.md) |
| Capacity auto-rerun | reruns only the failed jobs of a run that was cancelled because no runner picked it up | `.github/workflows/ci-rerun-capacity.yml` |
| Fix-tests rule | every bug-fix commit (`fix:` subject, `Fixes-Test:` trailer) has a test that fails on its parent and passes on the fix | `scripts/check-fix-tests.py`, [docs/fix-tests.md](docs/fix-tests.md) |
| Ledger check | the ledger is append-only and well formed | `scripts/ledger-check.py` |
| Rules table | each standing rule and the check that enforces it | [docs/rules.md](docs/rules.md) (coming) |

## Working rules

- Commit identity: `paulovitorjp <paulovitorjp@users.noreply.github.com>`.
- Never force-push.
- Merging is the product manager's call unless it is delegated to you.
- Release rule: once the gate, CI and verify-sparkdown all pass, a release
  ships automatically. The auto-publish switch stays **off** until
  verify-sparkdown is proven.
- Special advisories need the owner's own typed go.
- Keep wording in the repository neutral (see `docs/rules.md`). Keep secrets
  out of chat, logs and commits.

# Rules and what enforces them

Each standing rule below has a check you can run. A new check sits next to the
older safeguard for the same job; nothing was removed. The last column names
that older safeguard.

| Rule | Enforcer | Runs | Verify | Older safeguard (kept) |
|---|---|---|---|---|
| Commit messages and CHANGELOG additions use neutral wording (no term from the wording list, no issue identifiers) | `scripts/check-wording.py`, hashes in `scripts/wording-hashes.txt`; hooks `scripts/hooks/commit-msg` and `scripts/hooks/pre-commit` (install: `bash scripts/install-hooks.sh`); CI job **Rules / Wording** | Locally on commit; in CI for every commit of a pull request and every push to main | `bash scripts/tests/rules.sh` (WordingMessage, WordingRange, WordingHooks); by hand: `python3 scripts/check-wording.py --message-file FILE` | `scripts/release-notes.py --check` still checks the CHANGELOG entry format in CI |
| Fixes go straight to main | This table. No check asks for a pull request: the Rules jobs also run on a push to main, after the push, and only report. Branch settings are not changed. | On every push to main | Push a plain commit to main: the push is accepted and Rules / Wording runs on it | CI on push to main (`.github/workflows/ci.yml`) |
| A bug-fix commit comes with a test that fails on its parent; from 12a6901 on, at least one such test must run and fail there (a Rust test that only fails to compile, or a test file that does not load, does not count by itself) | `scripts/check-fix-tests.py` (docs/fix-tests.md) | CI job **Fix commits have a test that fails on the parent**; release gate step `fix-tests` (`scripts/release-gate.sh`, after the Rust tests) | `bash scripts/tests/check-fix-tests.sh` | The existing test jobs in CI |
| Commit subjects start with a type: `fix`, `feat`, `chore`, `docs`, `test`, `refactor`, `ci`, `build` or `perf`, an optional `(scope)` and `!`, then `: ` | `scripts/check-commit-prefix.py`; CI job **Rules / Commit subjects (conventional type prefix)** | Every commit of a pull request and every commit of a push to main; only that range, never older history. Merge commits and bot commits are exempt, as for the wording check | `bash scripts/tests/rules.sh` (CommitPrefix); by hand: `python3 scripts/check-commit-prefix.py --base A --head B --skip-bots` or `--subject TEXT` | `check-fix-tests.py` treats `fix:` subjects as fixes; older fixes without the prefix are checked with `--commit SHA` |
| A release is cut only after the full release gate passes on that exact commit | Workflow **Strict release gate** (`.github/workflows/release-gate.yml`, ubuntu-24.04 with Xvfb) runs `scripts/release-gate.sh --release <sha>`, posts the commit status `release-gate/strict` with the run URL, and on PASS adds a `release gate PASS for <sha12>` row (commit, tree, run URL, PASS) to `docs/release-ledger.tsv` on main. `scripts/release.sh` never runs the gate on the Mac: `scripts/check-gate-pass.py` reads the status, the run (this workflow, workflow_dispatch from main, titled with the sha, success) and the ledger row with gh api, before anything is built or signed and again right before the tag, and refuses when any is missing. The version bump must already be on main and gated. Any FAIL or PENDING step means no PASS. `GATE_ALLOW_PENDING=1` is for local runs only: `release.sh` and `--release` refuse it, and a run that uses it says so and never prints ALL PASS. macOS UI journeys come in as DESKTOP evidence through verify-sparkdown | When a release is cut (not for `--manifest-only`); `gh workflow run release-gate.yml --ref main -f sha=<sha>` first. A pull request that changes the workflow or the gate runs it on its base commit as a TEST proof run (`release-gate/proof`, nothing written) | `bash scripts/tests/rules.sh` (GatePass, ReleaseScriptGate); `python3 scripts/check-gate-pass.py <sha>`; by hand `bash scripts/release-gate.sh <sha>` ends with `GATE: ALL PASS` and exit 0 | `release.sh` still runs its own tsc, vitest, build, npm audit, fmt, clippy, cargo test and cargo audit |
| The scenario set, its pin and the release path have one owner | `.github/CODEOWNERS` (@paulovitorjp): the scenarios, `scripts/release-gate.sh` (it holds the pin; there is no env override), `scripts/release.sh`, `scripts/check-gate-pass.py`, `.github/workflows/release-gate.yml` and the tag-triggered package and checksum workflows | Every pull request that touches them | Open a PR that touches one: review from the owner is requested | The Scenarios guard workflow and the gate's `verify-scenarios-pin` step |
| AUR publishing stays off | `scripts/check-no-aur.py`; CI job **Rules / AUR publishing stays off** | Every pull request and push to main | `python3 scripts/check-no-aur.py`; tests in NoAur (a publish step fails, the local PKGBUILD refresh and the makepkg test build pass) | The PKGBUILD in `packaging/aur/sparkdown-bin` is only updated in the repo by `scripts/update-pkgbuild.sh`; nothing uploads it |
| Signing secrets are never printed | `scripts/scan-secrets.py`; workflow **Scan CI logs for signing secrets** (`.github/workflows/scan-logs.yml`) scans the logs of each finished run; release gate step `secret-scan` (`scripts/release-gate.sh`) runs it over the gate's `*.log` files, right before the summary. A hit names the file and line only. | After every CI, E2E, package, checksum, Pages, verify and Rules run; at the end of each gate run | `bash scripts/tests/rules.sh` (SecretScan); by hand: `python3 scripts/scan-secrets.py <dir>` or the workflow with a run id | `scripts/release.sh` copies the updater key into a plain variable, unsets the exported name, and passes the key only to the signing build command; `scripts/check-updater-sig.py`; `persist-credentials: false` on checkouts |
| One release, no piecemeal | `scripts/check-pending-release.sh`, called by `scripts/release.sh` before anything else (not for `--manifest-only`, which only refreshes `latest.json` of a release that exists); CI job **Rules / No open pending-release items** reports the same on a tag push | When a release is cut; on a tag push | `bash scripts/tests/rules.sh` (PendingRelease, including `release.sh` stopping before its branch check); label: `gh issue list --label pending-release --state open` | `scripts/release.sh` requires a clean tree on main and an unused tag; `scripts/check-release-gate.sh` |
| The test-only e2e feature never ships | `scripts/check-release-gate.sh` | CI **Release gate** job; release gate steps `release-gate-script` and `release-binary-gate` (`scripts/release-gate.sh`) | `bash scripts/check-release-gate.sh` | (this is the older check) |
| A published release is checked end to end | `scripts/verify-release.py` (docs/verify-release.md) | Workflow **Verify release** | `bash scripts/tests/verify-release.sh` | workflow **Release checksums** (.github/workflows/release-checksums.yml) writes SHA256SUMS |
| A job cancelled for lack of a runner is rerun | `scripts/ci-rerun-capacity.py` | Workflow **Rerun runner-capacity cancellations** | `bash scripts/tests/ci-rerun-capacity.sh` | Rerunning failed jobs by hand |

## Wording list

The list is stored as SHA-256 hashes of lowercase terms, so the terms are not
written anywhere in the repo. A message is split into words (also at camelCase)
and each word, and each pair of neighbouring words joined with `-`, is hashed and
looked up. Decisions:

- Whole words only. A different word that contains a listed one is not a hit,
  and a listed word with an ending that makes a different word is not a hit
  (the adverb of a listed adjective, for example).
- Regular endings are covered for listed verbs and nouns that take them
  (plural, past, -ing, -ion, -er). Short adjectives and acronyms are listed
  exactly.
- A hyphenated compound is split, so a compound that contains a listed word is
  a hit. Reword it: say "guarded branch" instead of the hyphenated form, and
  name the thing a policy allows instead.
- One pair is allowed on purpose: the hyphenated phrase for a match that cares
  about letter case.
- An identifier is a listed prefix followed by digits (with or without `-`).
  Pull request numbers such as `(#272)` are fine.
- Commits by bots (name or address with `[bot]`) are skipped in CI: their text
  is copied from upstream release notes.
- Merge commits are skipped. Only lines added to CHANGELOG.md are checked.
- The error says that a term from the list was used, and gives the commit or the
  file and line. It never prints the term.

Add a term:

    printf %s TERM | python3 scripts/check-wording.py --hash [--exact]

Paste the output under `[terms]` in `scripts/wording-hashes.txt`. Without `--exact` the
output also covers regular endings.

## Direct push to main

The documented flow for a fix is a commit pushed to main. The Rules workflow
runs on that push, so a wording problem shows up as a failed check on the
commit, not as a refused push. The only thing that stops a push is a local hook
on the machine that makes the commit (install it with `scripts/install-hooks.sh`).

## Not enforced by this repo

These live in how the agents work on the box, not in files here: merging is
Sparky's call, no force-push, the org token is only used through `GH_TOKEN` or a
credential helper, no signing keys on a command line, load caps for builds.

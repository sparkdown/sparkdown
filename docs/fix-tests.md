# Fix commits come with a test

Every bug-fix commit must add or change a test that **fails on the commit's
parent and passes on the commit**. The test is what shows the cause was found:
a fix whose test already passes before the fix, or that has no test, is not
shown to fix anything. `scripts/check-fix-tests.py` checks this.

## What counts as a bug fix

A non-merge commit is a fix when any of these is true:

- its subject starts with `fix:` or `fix(scope):` (also `fix!:`), any case;
- its message has a `Fixes-Test: <name>` trailer. This marks the commit as a
  fix and names the test; the name (a test title, a Rust test name, or a test
  file) must be one of the tests that fail on the parent;
- it is named on the command line with `--commit SHA`.

Pull requests are squash-merged, so the pull request title counts too: when it
starts with `fix:`, the whole pull request is checked as one change, from the
merge base to its head.

Other commits (`feat:`, `docs:`, plain sentences) are not checked.

Every new commit's subject must start with a type (`fix:`, `feat:`, ...; see
docs/rules.md and `scripts/check-commit-prefix.py`), so a fix says `fix:`. A
fix from before that rule, or one filed under another type, is checked by
naming it: `--commit SHA` (repeatable) checks that commit as a fix whatever
its subject, and needs no range.

## What the check does

For each fix commit it finds the tests the commit added or changed:

| Kind | Found as | Run as |
|---|---|---|
| vitest | `*.test.ts`, `*.spec.ts` (and tsx/js) in a directory with a `package.json` | `vitest run --maxWorkers=2` on those files |
| Rust | `#[test]` fns that are new or whose body changed | `cargo test --locked -- <names>` |
| script | `scripts/tests/*.sh` and `scripts/tests/*.py` | `bash` / `python3` on the file |

Then, in a temporary git worktree (your checkout is not touched):

1. check out the parent and apply the new tests: vitest and script test files
   are taken from the fix commit; for Rust only the hunks inside test code
   (`#[cfg(test)]` modules and `#[test]` fns, or a `tests/` directory) are
   applied, so the fix itself is not;
2. run them: **at least one must run and fail on an assertion**. The check
   reads this from the runners' output, not from exit codes alone:
   - cargo: a test reported `test <name> ... FAILED` whose
     `---- <name> stdout ----` section shows a failed assertion (`assert!`,
     `assert_eq!`, `assert_ne!`: the message starts with `assertion`). A panic
     from `unwrap`, `expect`, an index, `todo!()` or `panic!()`, and an `assert!`
     with its own message, do not count; use `assert_eq!` for the comparison;
   - vitest: a test the JSON report lists as `failed` with an
     `AssertionError` in its failure messages (what `expect()` throws);
   - a script test: exit status 1 and no crash in the output (a syntax error,
     a missing command or file, an unbound variable, an import error); for
     Python, unittest's `FAILED (failures=N` or an `AssertionError`.
   These do not count by themselves: a Rust test that does not compile on the
   parent (it uses the API the fix adds), a vitest file that does not load, a
   test that throws some other error (`TypeError: x is not a function`), an
   import error, `FAILED (errors=N)` with no failures, or any other exit
   status. They are fine next to a test that does fail on an assertion, for
   example a vitest or script test in the same commit, or a Rust test in
   another crate;
3. check out the fix commit and run them again: **all must pass**.

The check fails when a fix commit changes no test, when every test already
passes on the parent, when the only failures on the parent are compile or load
failures (`no test runs and fails on an assertion on the parent`), when a
No-Test-Reason commit changes code (below), or when a test fails on
the fix commit. It reports the
test names that fail on the parent. A run that gives no verdict (for example a
missing tool, or a Rust test name that did not run) is reported as an error,
exit status 2, and also fails the job.

The assertion rule and the code-path limit on No-Test-Reason apply to fix commits that are not ancestors of
`12a690156b1739b78bf522df6642f3c2ff97dd91` (main when the rule came in,
`RUN_FAILURE_SINCE` in the script). Older commits are not rechecked: for them a
compile-only failure or a crash on the parent still counts, and the run
prints a note saying so, and No-Test-Reason is accepted for any change. `--run-failure-since <sha>` moves the cutoff (the tests use it).

A vitest file runs as a whole: one failing test in a changed file is enough on
the parent. Rust tests are chosen by name, so keep names unique.

## Opting out

`No-Test-Reason: <text>` in the commit message (or, for a pull request checked
as one change, in the pull request description) skips the check for that
commit, but only when every changed path is a Markdown file anywhere (`*.md`,
`CHANGELOG.md`, `docs/**/*.md`) or under `website/whats-new/**`. Any other
path needs a test, including `packaging/`, `frontend/package.json` and the
lockfile, `frontend/vite.config.ts`, `frontend/index.html`, `website/` outside
`whats-new/`, `e2e/`, `.cursor/`, `.github/` and files under `docs/` that are not
Markdown, such as `docs/release-ledger.tsv` or images (`NO_CODE_PREFIXES` in the
script).
A No-Test-Reason commit that changes any of them
fails and names those files. The text is required, and the run prints
`NO-TEST OPT-OUT` with the reason and a warning annotation in CI. At the end,
a passing run lists every opt-out it accepted, one line each:
`NO-TEST OPT-OUT <sha> <subject> -- Reason: <text>`; the release gate's
summary repeats those lines under "fix-tests opt-outs". Use it for fixes a
test cannot show: wording in docs, a comment in a Markdown file.

## Where it runs

- **Pull requests:** the `Fix commits have a test that fails on the parent`
  job in `.github/workflows/ci.yml`. It lists the fix commits first and only
  installs npm packages or the Tauri system packages when a fix commit needs
  them. A pull request without fix commits passes right away.
- **The release gate:** `scripts/release-gate.sh` runs
  `check-fix-tests.py --since-last-tag` after the Rust tests, so every fix
  commit since the last release tag is checked. The gate runs in the
  **Strict release gate** workflow (`.github/workflows/release-gate.yml`) on
  the commit to release; `scripts/release.sh` refuses to build or tag without
  its recorded PASS (`scripts/check-gate-pass.py`), so a failure stops the
  release.
- **By hand:**

      python3 scripts/check-fix-tests.py --since-last-tag
      python3 scripts/check-fix-tests.py --range v0.4.8..v0.4.9
      python3 scripts/check-fix-tests.py --commit 6aa4cb7      # treat one commit as a fix
      python3 scripts/check-fix-tests.py --since-last-tag --plan   # list only

  Run `npm ci` in `frontend/` first. Cargo uses `CARGO_TARGET_DIR` when it
  is set, `CARGO_BUILD_JOBS` defaults to 2, and every test run starts with
  `nice -n 19`.

Exit status: 0 pass, 1 a fix commit failed the check, 2 no verdict.

`bash scripts/tests/check-fix-tests.sh` runs the tests for the script: shell,
Rust and vitest fixtures in throwaway git repositories.

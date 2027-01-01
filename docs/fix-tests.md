# Code changes come with a test

Every commit that changes code (and every bug-fix commit) must add or change a
test that **fails on the commit's parent and passes on the commit**. The test is what shows the cause was found:
a fix whose test already passes before the fix, or that has no test, is not
shown to fix anything. `scripts/check-fix-tests.py` checks this.

## What is checked

The check goes by what a commit **changes**, not by what its subject says. A
non-merge commit is checked when any of these is true:

- it changes a code path, whatever its type (`chore:`, `feat:`, `docs:`, `refactor:`, a
  plain sentence). **Every path is code except Markdown files (`*.md`, anywhere) and
  anything under `website/whats-new/`.** That includes manifests and lockfiles
  (`Cargo.toml`, `Cargo.lock`, `package.json`, `package-lock.json`), `tauri.conf.json`,
  `capabilities/`, `build.rs`, `vite.config.ts`, `tsconfig.json`, `index.html`, `e2e/`,
  `worker/`, `packaging/`, `src-tauri/resources/`, `.github/CODEOWNERS`, `.github/dependabot.yml`
  and the rest of `.github/`, `website/` outside `whats-new/`, and files under `docs/` that
  are not Markdown. A symlink or a submodule anywhere counts as code even when it is
  named `.md`, and so does a path with a control character in its name (the diff is
  read with `-z` and split on NUL, so a path with a space, a quote or a newline stays
  one path). This is the same list that `No-Test-Reason` accepts (below);
- its subject starts with `fix:` or `fix(scope):` (also `fix!:`), any case;
- its message has a `Fixes-Test: <name>` trailer. This marks the commit as a
  fix and names the test; the name (a test title, a Rust test name, or a test
  file) must be one of the tests that fail on the parent;
- it is named on the command line with `--commit SHA`.

Pull requests are squash-merged, so what lands on main is one commit with the
pull request title as its subject. A pull request is therefore also checked as
one change, from the merge base to its head, when its title starts with `fix:`
or when the whole change touches a code path, whatever the title says. The
release gate checks every commit since the last tag the same way, so a squash
commit titled `feat: ...` that changes `scripts/` needs its test too.

A commit that changes no code path and is not a fix by its subject or trailer
(Markdown, `website/whats-new/`) is not checked.

Every new commit's subject must start with a type (`fix:`, `feat:`, ...; see
docs/rules.md and `scripts/check-commit-prefix.py`), so a fix says `fix:`. The
type is only a label for people: a fix filed under another type is checked
anyway when it changes code, and `--commit SHA` (repeatable) checks any commit as
a fix, with no range needed.

### The refactor exemption

A `refactor:` commit (also `refactor(scope):` and `refactor!:`) is exempt from the
test requirement when **all** hold:

1. it changes no test file: nothing under `scripts/tests/`, any `tests/` or
   `__tests__/` directory, no `*.test.ts` / `*.spec.ts` file, and no Rust `#[test]`
   fn;
2. the full suite passes on its parent **and** on the commit. The suite is every
   `scripts/tests/*.sh`, `vitest run` in `frontend/` and `cargo test --locked` in
   `src-tauri/` (see "Replacing the suite" below for the one switch that changes it);
3. **no test was removed.** A Rust test that is newly marked `#[ignore]` counts as removed
   (`cargo test -- --list --ignored`). The tests the parent lists and the tests the commit lists are
   compared: `cargo test -- --list` in `src-tauri/` (inline `#[test]` fns in
   `src/*.rs` and the files in `tests/`) and `vitest list` in `frontend/` (in-source
   tests included). A test that is in the parent's list and not in the commit's (deleted,
   or renamed, which looks the same) refuses the exemption, even though the suite is green.

If a test file changed, a test was removed, or the suite does not pass on either side
(or cannot run, or a list cannot be made), the exemption is refused, the output says why,
and the normal rule applies, so the commit then needs a test that fails on the parent.

**Dependency bumps** use the same path, whatever their subject says (`chore(deps):`, `build(deps):`, `fix(deps):`,
a plain sentence). A commit is a dependency bump when every changed path is a modified lockfile
(`Cargo.lock`, `package-lock.json`) or a modified manifest (`Cargo.toml`, `package.json`) that
differs from its parent only in versions: the version of a dependency (a version requirement,
not a git URL or a path; a range joined with `||` is not read as a version), or the version of the package.
A lockfile change is a bump only when it moves packages that already exist to other versions: in
`package-lock.json` only `version`, `resolved` and `integrity` may differ (and on a package that moves, the semver ranges in its
`dependencies`, `devDependencies`, `peerDependencies`, `optionalDependencies` and `engines`; in the root entry, the range of a top-level package that moves; everything is keyed by the full path in the lockfile, so a nested copy that moves does not count for the top-level package of the same name), no package may be
added or removed, no package that changes may have an install script (a package with one that the commit does not touch is fine), and `resolved` must be the registry URL of that package
and version; in `Cargo.lock` the package names must stay, a package that moves must come from the crates.io registry (a `source` line equal to it), and a package with no source (a workspace or path crate) or from another source must not change, except for its dependency list. A value counts as a range only when it is a semver range (`^1.2.0`, `~1.2`, `>=2 <3`, `1.x`; alternatives joined with `||` count only when every alternative is one: `^16 || ^17` does, `^1 || file:../x` does not; a manifest range still may not use `||`; a pre-release or build part is read only after a full `x.y.z`, so `1-evil` is not a range; a value longer than 256 characters is not a range, and the patterns match in linear time); a git URL, `github:`, `file:`, `link:`, `workspace:`, an
`npm:` alias, an http(s) URL or a dist-tag must stay as it is. A dependency name that is added to or removed from a table is refused unless the name is
itself a package that moves (the copy the name resolves to from that entry, nearest `node_modules/` first) and the table belongs to a package that moves (never in the root entry). A new or removed dependency, a feature,
a script, an edition, a name, a source change, a manifest that cannot be read, or any other changed
path, makes it an ordinary change that needs a test. A bump must pass all three conditions above;
the output calls it `dependency bump` and lists it as `REFACTOR EXEMPT`.

A commit that changes a `package-lock.json` is tested against what that lockfile installs, not against the
node_modules of the checkout: on each side (the parent, then the commit) the script runs
`npm ci --ignore-scripts --no-audit --no-fund` in the package directory of every changed lockfile in the worktree (a directory that the
suite does not use, such as `worker/`, included), from the lockfile of the commit that is checked out there, and runs
the suite on the result (a lockfile that the commit adds is installed on the commit side only, one that it deletes or moves on the parent side only; a side without the lockfile uses the node_modules of the checkout). The install scripts of the packages do not run (the suite needs none: a root script it needed would be run by name after the install). The checkout's own node_modules are not read or changed. If an
install fails (or `npm` is missing, or the install runs out of time), the exemption is refused and the output says so
(`npm ci failed in frontend for <sha> (exit N)`), and the normal rule applies. A commit that changes only
a manifest (a version in `package.json` with the lockfile as it was) keeps using the node_modules of the checkout,
and so does every other commit. In CI the job's own `npm ci` step still runs first; the two installs in the worktree
come on top of it. A refactor
with a `No-Test-Reason` trailer is not exempt either (that trailer only covers
documentation). Every exemption is listed at the end of the run as
`REFACTOR EXEMPT <sha> <subject> -- ...`, and the release gate's summary repeats
the lines under "fix-tests refactor exemptions".

### Bumps by dependabot[bot]

A dependency bump by dependabot[bot] often changes a lockfile by more than a move: a crate or a package is added or
dropped, or a second version of one comes in (the rule above refuses that). Such a commit is exempt on its own terms,
with the same suite run as a refactor, when **all** hold:

1. the commit's **author email** is exactly `49699333+dependabot[bot]@users.noreply.github.com` (no case folding,
   no trimming; the author name and the committer are not read, and a lookalike address does not match). A pull
   request, which is checked as one change, qualifies only when it has at least one commit and **every** commit in it
   (merges aside) has that author email;
2. every changed path is a **modified** file named `Cargo.toml`, `Cargo.lock`, `package.json` or `package-lock.json` (in any
   directory). A path that is added, deleted, a symlink or a submodule, or any other file, refuses the exemption;
3. a manifest (`Cargo.toml`, `package.json`) differs from its parent only in the version requirement of a
   dependency that exists on both sides: in `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, their
   `[target.<cfg>.*]` forms and `[workspace.dependencies]` of `Cargo.toml`, and in `dependencies`, `devDependencies`, `peerDependencies`, `optionalDependencies` of
   `package.json`. A value counts as a version only when it is a semver range as in the section above (no `||`); a git
   URL, a path, an alias or a dist-tag must stay as it is. A dependency added or removed, a feature, a script, a build
   script, the package version or name, `[features]`, `[profile]`, and any other key must stay as it is. A manifest
   that cannot be read refuses the exemption;
4. a lockfile (`Cargo.lock`, `package-lock.json`) may change in any way, as long as it is a modified file that parses
   on both sides (TOML, JSON).

A commit that is also a dependency bump under the section above is handled there (`REFACTOR EXEMPT`), whoever its author is.
The new path is for the rest. It runs the same full suite on the parent and on the commit (the npm install of
a changed `package-lock.json` included), refuses on a changed test file, a removed test or a failing suite, and then the
normal rule applies. It does not apply to a commit with a `Fixes-Test` trailer, one named with `--commit`, or one from
before the path rule. The output calls it `dependabot bump`, counts it as `N dependabot-exempt` in the result line and lists it
at the end as `DEPENDABOT EXEMPT <sha> <subject> -- ...`.

The author email is text in the commit: anyone who can push can write it, and the check does not read signatures.
What the exemption accepts is therefore limited by the file and manifest rules above and by the suite, not by who
wrote the commit. A commit whose lockfile change adds a package is judged only by the suite, so a review of a bump
that adds or changes packages still matters. The release gate's summary repeats the `DEPENDABOT EXEMPT` lines under
"fix-tests dependabot exemptions" (or says `none`).

### Workflow action pin updates

A change that only moves workflow actions from one pinned commit to another is exempt on its own terms, with the
same suite run as a refactor, when **all** hold:

1. every changed path is a **modified** file directly under `.github/workflows/` named `*.yml` or `*.yaml`, and it is a
   regular file (mode `100644`) on both sides. A file that is added, deleted or renamed, a symlink, a workflow in a
   subdirectory, or any other path refuses the exemption;
2. the file has the same number of lines before and after, and every line that differs is a `uses:` step on both
   sides (`- uses: ...` or `uses: ...`) that names an action as `owner/repo` or `owner/repo/subpath` pinned to a full
   40-character lowercase hex commit SHA, with an optional trailing comment (`# v5.0.1`);
3. on such a line only the SHA and the comment may differ: the indentation, the `- `, the spacing and the action
   name stay as they are, and the SHA itself must change. At least one pin must change in each changed file;
4. in both the parent version and the commit version, that line is a real mapping entry `jobs.<id>.steps[*].uses`
   (a step) or `jobs.<id>.uses` (a job that calls a reusable workflow). The check reads the block structure of each
   version with a small reader in `scripts/check-fix-tests.py` (Python standard library only). A `uses:` line that
   sits inside a block scalar (`|`, `|-`, `|+`), a folded scalar (`>`, `>-`, `>+`), a quoted scalar that spans lines,
   a flow collection, a comment, or the continuation lines of a plain scalar, and a `uses:` key under any other key
   (`env:`, `with:`, `run:` and so on), is not such an entry. A file that uses a construct that reader does not
   follow (an anchor, an alias, a tag, a quoted key, a tab used for indentation, more than one document) gets no
   exemption.

A changed `run:`, `env:`, `permissions:`, `name:`, trigger or `with:` line, a line added or removed, a ref that is a
tag, a branch or a short SHA, a quoted value, a local (`./...`) or `docker://` action, a different action name, or a
comment-only change makes it an ordinary change that needs a test. The subject does not matter. The rule applies to
each commit and to the pull request as a whole, so a squash commit on main is judged like the pull request was. It
runs the full suite on the parent and on the commit, refuses on a changed test file, a removed test or a failing
suite, and then the normal rule applies. It does not apply to a commit with a `Fixes-Test` trailer, one named with
`--commit`, or one from before the path rule. The output calls it `workflow action pin update` and lists it as
`REFACTOR EXEMPT`.

### The test-only exemption

A commit that changes **only test files** needs no test that fails on its
parent: there is nothing it could fail on. It is exempt when **both** hold:

1. every changed path is a test file that the default suite runs: a script test directly under
   `scripts/tests/` (`*.sh`, `*_test.py`), a `*.test.ts` or `*.spec.ts` file under
   `frontend/` (vitest), or a `.rs` file under `src-tauri/tests/` (cargo test). A test file the
   suite does not run (for example `worker/src/*.test.ts`, `e2e/`, or a `*_test.py` outside
   `scripts/tests/`) is an ordinary change and needs a test that fails on its parent;
   a modified `.rs` file elsewhere (for example `src-tauri/src/git_write.rs`) counts too when **every
   changed line in it is inside a test-only module** (see "Rust test modules" below);
   and none of them is something the gate itself uses (next list);
2. the full suite (the one the refactor exemption runs) passes on the commit;
3. no test was removed (the same list comparison as the refactor exemption, parent against
   commit) and no test file was deleted.

These paths are never covered, so a commit that changes any of them goes by the
normal rule:

- **fixtures and helpers:** everything under `scripts/tests/` that is not a
  test script (for example `scripts/tests/fixtures/gate-pass/`, the recorded
  answers that `check-gate-pass.py` is tested against, and
  `scripts/tests/fixtures/ci-rerun/`), any file in a directory named
  `fixtures`, `__fixtures__`, `__mocks__`, `helpers`, `support`, `common` or `testdata`,
  and `conftest.py`, `setup.ts`, `mod.rs`;
- **tests of the gate's own scripts:** `check-fix-tests.sh`, `check_fix_tests_test.py`, `rules.sh`, `rules_test.py`, `ledger.sh`, `ledger_test.py`,
  and the tests of the release pipeline: `verify-release.sh`, `verify_release_test.py`, `release-checksums.sh`,
  `install-linux-verify.sh`, `ci-rerun-capacity.sh`, `release-notes.sh`, `site-dmg-size.sh`
  in `scripts/tests/` (the list is `GATE_TESTS` in the script). They guard the checks
  the release gate runs, so changing them needs a test that fails without the change;
- any other file, a symlink, a submodule, and a path with a control character.

The exemption is for any subject except `fix:`, and not for a commit with a
`Fixes-Test` or `No-Test-Reason` trailer. When it is refused the output says which
path or which suite run was the reason, and the normal rule applies. The suite
runs on the commit only (nothing on the parent needs to pass). Every exemption
is listed at the end of the run as `TEST-ONLY EXEMPT <sha> <subject> -- ...`, and the
release gate's summary repeats the lines under "fix-tests test-only
exemptions" (or says `none`), next to the refactor exemptions. Both kinds of line are
printed at the end of every run, also when the run fails, so the gate summary lists them
whatever the result.

### Rust test modules

A modified `.rs` file counts as a test file when every changed line is inside a module under
`#[cfg(...)]` whose condition needs `test`: the same rule that decides which Rust tests a fix
commit may bring onto its parent (`cfg(test)`, `all(test, ...)`, `any(...)` only when every term
needs `test`; `any(test, unix)`, `not(test)`, `feature = "test"` and `testing` don't count). The
lines a module owns run from its `#[cfg]` line to its closing brace, so an added or removed `use`
inside the module counts. The file is compared with the same file on the parent after taking those
modules out of both; the two must be identical. So:

- a changed line outside a test module, in the same file, takes the file back to the normal rule
  (one hunk inside and one outside is not test-only);
- a change that adds, removes or edits the `#[cfg]` line so that a module starts or stops needing
  `test`, or that moves a brace so a module grows or shrinks, changes what is outside and is not
  test-only;
- a `fix:` commit is never exempt, as before: a commit that fixes code still needs a test that
  fails on its parent;
- a new file, a deleted file, a symlink, and the helper paths above are not covered (a new `.rs`
  file with a test module needs a test, or goes in `src-tauri/tests/`).

Known limits: a `#[test]` fn outside a test module does not count; a module that shares a line with
other code, whose braces don't match, or that a macro writes is not found, so a file with one goes
by the normal rule; `#[path]`, `include!` and a `mod x;` whose body is in another file are not
followed. The scan is one pass over each side of the file (linear).

### Replacing the suite

`--suite-cmd COMMAND` replaces the suite of the two exemptions with one shell command. It is for the
script's own tests only: it does nothing unless `FIXTEST_ALLOW_SUITE_CMD=1` is set in the environment
(the tests set it), and it is refused, with exit status 2, when `CI` is `true`, when `GITHUB_ACTIONS`
is set, or when `SPARKDOWN_RELEASE_GATE` is set (the release gate sets it). `ci.yml` and
`release-gate.sh` never pass the flag.
The npm install for a lockfile change belongs to the default suite: with `--suite-cmd` nothing is installed.

### Commits from before the path rule

Commits at or before `efc480d21cf6580895d0054fd65780fa9a0600d9` (main's head before this rule came in,
`PATH_RULE_SINCE` in the script, hardcoded like `RUN_FAILURE_SINCE` and with no override) are judged by the rule
that was in force then: a commit is checked only when its subject starts with `fix:` or it has a
`Fixes-Test` trailer (or it is named with `--commit`), and it gets none of the exemptions. So `54b73c4` (#269,
`Website: link v0.4.9 downloads`) is not checked. Commits after the cutoff get the path rule. The
run-failure cutoff (`12a6901`) is unchanged.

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

The check fails when a checked commit changes no test, when every test already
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
Markdown, such as `docs/release-ledger.tsv` or images (`NO_CODE_PREFIXES` and
`NO_CODE_SUFFIXES` in the script). This is the list of code paths in "What is checked".
A No-Test-Reason commit that changes any of them
fails and names those files. The text is required, and the run prints
`NO-TEST OPT-OUT` with the reason and a warning annotation in CI. At the end,
a passing run lists every opt-out it accepted, one line each:
`NO-TEST OPT-OUT <sha> <subject> -- Reason: <text>`; the release gate's
summary repeats those lines under "fix-tests opt-outs". Use it for fixes a
test cannot show: wording in docs, a comment in a Markdown file.

## Where it runs

- **Pull requests:** the `Fix commits have a test that fails on the parent`
  job in `.github/workflows/ci.yml`. It lists the commits to check first and only
  installs npm packages or the Tauri system packages when one needs them (a
  `refactor:` or test-only commit needs both, for the suite). A pull request that
  changes no code path passes right away.
- **Pushes to main:** the same job runs on the push, over the pushed range
  (`--push-before $BEFORE --head $AFTER`, that is `github.event.before..github.event.after`),
  so a squash commit that lands without its test turns the check on that commit red.
  A `before` of all zeros (a new branch), a `before` the clone does not have, and a
  `before` that is not an ancestor of `after` (a force-push) cannot give a range, so
  the check covers everything since the last release tag instead (the output says
  which case it was). No repository setting is involved; the job is a plain check on the
  commit. It is a warning light, not the hard stop: the release gate (next) runs the
  same script over everything since the last tag, so a commit that failed on
  push fails the gate too.
- **The release gate:** `scripts/release-gate.sh` runs
  `check-fix-tests.py --since-last-tag` after the Rust tests, so every commit
  since the last release tag that changes code, or is a fix, is checked. The gate runs in the
  **Strict release gate** workflow (`.github/workflows/release-gate.yml`) on
  the commit to release; `scripts/release.sh` refuses to build or tag without
  its recorded PASS (`scripts/check-gate-pass.py`), so a failure stops the
  release.
- **By hand:**

      python3 scripts/check-fix-tests.py --since-last-tag
      python3 scripts/check-fix-tests.py --range v0.4.8..v0.4.9
      python3 scripts/check-fix-tests.py --commit 6aa4cb7      # treat one commit as a fix
      python3 scripts/check-fix-tests.py --since-last-tag --plan   # list only
      python3 scripts/check-fix-tests.py --push-before <sha> --head <sha>   # a push range

  Run `npm ci` in `frontend/` first. Cargo uses `CARGO_TARGET_DIR` when it
  is set, `CARGO_BUILD_JOBS` defaults to 2, and every test run starts with
  `nice -n 19`.

Exit status: 0 pass, 1 a checked commit failed the check, 2 no verdict.

`bash scripts/tests/check-fix-tests.sh` runs the tests for the script: shell,
Rust and vitest fixtures in throwaway git repositories. A small repository with a
vitest project and a cargo crate runs the real default suite (all three steps)
for a passing refactor, one rejected because the suite fails on the commit, one
rejected because a test file changed, and a test-only commit. The CI job
`Fix-test check (script tests)` installs node (`npm ci`) and the stable Rust
toolchain for it and sets `FIXTEST_REQUIRE_TOOLS=1`, so a missing tool fails the job
instead of skipping those tests. Locally use `RUSTUP_TOOLCHAIN=stable` and `npm ci` in `frontend/`.

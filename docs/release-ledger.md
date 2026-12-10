# Release ledger

`docs/release-ledger.tsv` is the shared, append-only record of release
decisions: what was decided, by whom, and the evidence. One row per decision.
It is the place agents and people look to see what happened, instead of
digging through chat messages.

## Columns

Tab-separated, one line per row. Cells are single-line.

| Column | Content |
|---|---|
| date | when it happened, ISO 8601 with a time zone, e.g. `2026-12-09T20:54:04-06:00` (Central Time) |
| actor | who decided or did it: a person's or agent's name. `unknown` when it cannot be verified |
| decision | what was decided or done, one line |
| evidence | links or SHAs that show it: release URL, PR, commit, CI run. Pointers, not prose |

The seeded rows (the v0.4.x releases and the merges of PRs #269 to #273) use
`unknown` for actor: GitHub records the account that published or merged, but
not who made the call. Dates of releases are the GitHub publish times.

## Append-only

Existing lines are never changed or removed. A wrong row gets a new row that
says which earlier row it corrects. CI enforces this on pull requests and on
pushes to main with `scripts/ledger-check.py`, which also checks the header,
the column count (4), that no cell is empty, and that dates have a time zone.

## Appending a row

    python3 scripts/ledger-append.py --actor Sparky \
      --decision "ship 0.5.0 when gate, CI and verify-sparkdown pass" \
      --evidence "https://github.com/sparkdown/sparkdown/actions/runs/<id>"

The date defaults to now in Central Time. Tabs and line breaks in a cell
become spaces. The row is written only if the ledger stays append-only and
well formed; otherwise nothing is written. `--dry-run` prints the row and
writes nothing. The script does not commit: commit the row with your change,
or in a small ledger-only commit.

## The release gate ledger (branch release-gate-ledger)

Release-gate PASS rows do not go on main. The Strict release gate workflow
(`.github/workflows/release-gate.yml`) appends them, with the same scripts
and the same format, to `docs/release-ledger.tsv` on the branch
`release-gate-ledger`, which holds only that file. Writing them on main moved
main after the gate, so the release commit was no longer main's tip and
`release.sh` could not push. Now main does not move, and `release.sh` pushes
only the tag (`scripts/release-tag.sh`).

- Only the workflow's ledger job writes the branch, after a release PASS: it
  runs `ledger-append.py --file` and `ledger-check.py --branch
  release-gate-ledger` (append-only against the branch at GitHub), then
  pushes. The first row starts the branch with only the header.
- A push to the branch by anything else starts the **Release gate ledger**
  workflow, which fails and names the pusher (pushes made with the workflow's
  GITHUB_TOKEN start no workflows, so a run of it means someone else pushed).
- `scripts/check-gate-pass.py` reads the row from this branch and matches it
  field by field (actor, decision, commit, tree, run URL, PASS). A row alone
  never passes: the status must come from github-actions[bot] and point at a
  successful dispatch run of the workflow on main for that exact commit.

Other branches with "ledger" in the name, `release-ledger` and
`release-ledger-v2`, are earlier work branches for this ledger (not merged
into main, not ledger data). Nothing reads them; they were left in place.

## The pending-release queue

The GitHub label `pending-release` is the work queue for the next release.
The flow is in `worker.md`:

1. An item that is merged to main and should go out in the next release (a
   fix, a feature, a site change) gets the label `pending-release`, on its
   pull request or its issue. An open item can carry it too, to say it is
   planned for the next release.
2. Before a release, the queue is the list of labelled items:
   `gh pr list --label pending-release --state merged` and
   `gh issue list --label pending-release`.
3. When the release is published, the label is removed from the items it
   shipped, and a ledger row records the release with the release URL.

PR #277 added `scripts/check-pending-release.sh`, which makes the release
script refuse while an *open* issue or pull request still has the label. A
merged pull request with the label does not block it.

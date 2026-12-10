# SparkDown feature map (verify-sparkdown)

One file per user-facing feature: what it is, how a user reaches it, how to drive it with this skill's harness (scripts/vs.py), and its gotchas. The journeys (scripts/journeys.py) follow this map, and scenarios/journeys.json says which outcomes must hold.

| Feature | File | Journeys |
|---|---|---|
| Terminals and tmux sessions (local, no-folder, handoff, idle cleanup) | [terminals.md](terminals.md) | j01 j10 j16 j20 j21 j22 |
| Remote folders over ssh (open, switch, disconnect, passphrase, restore) | [remote.md](remote.md) | j01 j09 j11 j13 j14 j18 j19 j26 |
| Agent chips (grok) and the tools prompt | [agent-chips.md](agent-chips.md) | j23 j24 |
| Update chip, What's new, Check for Updates | [updates.md](updates.md) | j02 j03 j05 j15 |
| Status bar | [status-bar.md](status-bar.md) | j02 j08 |
| Windows, quit and restore | [windows.md](windows.md) | j04 j10 j25 j26 |
| Preview and Mermaid | [preview.md](preview.md) | j06 |
| Update server (worker/) and Rust race tests | [worker-and-tests.md](worker-and-tests.md) | j07 j12 j17 |

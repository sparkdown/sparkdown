# Agent chips and the tools prompt

## Sub-features
- Agent chips (`.terminal-agent-btn[data-bin=grok]`) in the **focused** pane's header, one per agent CLI found on the window's machine.
- First click when the machine's agent config lacks SparkDown: "Give Grok SparkDown's tools?" (`.mcp-prompt`: Install / Not now; Escape starts the agent without installing).
- The saved terminal layout marks the focused pane, so a reopened window keeps the chips where they were (item 24).

## How to get to it (user POV)
Open Terminals in a folder (local or on a host where `grok` is on the login PATH) and click the grok icon in the pane header.

## Driving it with tauri-driver
- `A.chip_rect()` → {x, y, pane}; `A.click_at(x, y)` clicks where the pointer is (important for item 24: the old bug moved the chip under the pointer).
- The host's config: `ctx.remote_grok_entry(False)` removes it before a journey.
- The grok on PATH is the bed's stub: `mcp add` writes `[mcp_servers.sparkdown]`, anything else idles.

## Gotchas
- Only the focused pane shows chips; clicking a pane body moves them.
- Not now vs Escape: both start grok; only Install writes the config.

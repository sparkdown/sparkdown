# Status bar

## Sub-features
Path, modified dot, branch, remote chip, Agent tools, update chip, counts (words, reading time, characters, lines), Ln/Col, Wrap. In narrow windows: the path goes first, then counts drop off whole from the end, then the chip label shortens; Ln/Col and Wrap always stay.

## How to get to it (user POV)
Always visible at the bottom of each window; narrow the window to see the order.

## Driving it with tauri-driver
- `A.resize(760)` (xdotool windowsize on the window found by its title), then `A.js(journeys.STATUS_GEOM_JS)` for rects, clipping and overlaps.
- IDs: #status-path, #status-branch, #status-agent, #status-update, #status-counts, #status-cursor, #status-wrap.

## Gotchas
The window won't go below 600 px wide. Resize waits 1.5 s for layout.

# Preview and Mermaid

## Sub-features
Editor / split / preview (Ctrl+1/2/3), Mermaid diagrams rendered in the preview, ids inside diagram labels kept from clashing with the app's own element ids.

## How to get to it (user POV)
Open a .md file and press Ctrl+3.

## Driving it with tauri-driver
Open the fixture (scenarios/fixtures/mermaid-ids.md copied into the profile), click it in #file-tree, Ctrl+3, wait for the svgs under #preview-pane, measure `g.node` label boxes.

## Gotchas
Mermaid renders asynchronously; wait for all three svgs.

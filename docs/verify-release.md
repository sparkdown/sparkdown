# Verifying a published release

`scripts/verify-release.py VERSION` checks what users get once a release is
published. It runs by itself after each release (`.github/workflows/verify-release.yml`,
on `release: published`) and by hand (Actions -> Verify release -> Run workflow,
or `python3 scripts/verify-release.py 0.4.9`). It exits 1 and prints one `FAIL`
line per mismatch; the workflow turns each into an error annotation.

| Check | What must be true |
|---|---|
| release | the tag is the GitHub latest release, published, not a draft |
| assets | the DMG, the macOS updater tarball, the AppImage, the .deb and the Windows installer are attached; each updater asset has its `.sig`; `SHA256SUMS` and `latest.json` are attached; nothing unexpected is attached |
| hashes, sums | every asset is downloaded and hashed; `SHA256SUMS` lists each one with that hash |
| sigs | every `.sig` carries the key id of `src-tauri/updater-pubkey.txt` and verifies against the file |
| manifest | `releases/latest/download/latest.json` lists this version and, per platform, the asset URL, the `.sig` text and the size |
| site | the home page download links point at this version's assets; What's new has an entry for it |
| facts | `facts.json` is built from the release assets; every "N MB" on the site and the "What's new in X" line match it |
| cask | `Casks/sparkdown.rb` in the tap has this version and the DMG hash; a missing cask fails |

The site and the tap are normally updated after publishing. `--wait SECONDS`
(the workflow uses 40 minutes after a publish) re-runs the whole check every
`--interval` seconds until it passes or the time is up; downloads are cached.
`--optional windows` lets a platform be missing from one release.
`--facts-out facts.json` writes the derived facts (the workflow uploads them).

The list of expected assets is in the script (`ASSETS`).
`scripts/tests/verify-release.sh` fails when a package workflow attaches a
file kind that the list does not have, or the checksums workflow skips one.

`bash scripts/tests/verify-release.sh` runs the tests against a local fixture
release, one broken thing per test.

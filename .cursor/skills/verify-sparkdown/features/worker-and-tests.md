# Update server (worker/) and Rust race tests

## Sub-features
The Cloudflare worker that serves update manifests (worker/: npm ci, audit, vitest, build), its lockfile with npm 10, and the run_argv retry tests for "Text file busy".

## How to get to it (user POV)
Not a UI feature: the journeys run the commands a maintainer would.

## Driving it with tauri-driver
No driver: j07/j12 copy worker/ into the run dir and run npm there (j12 with VERIFY_NODE22 first on PATH); j17 runs `cargo test --locked user_run::tests::run_argv` in src-tauri.

## Gotchas
npm audit needs the network. j17 compiles the test binary when the target dir is cold (minutes with CARGO_BUILD_JOBS=2).

---
name: dogfood
description: Build, debug, test, visually inspect or prepare a release of gratefulagents from inside gratefulagents itself.
---

Start with `git status -sb` and `make doctor`. Check space before a cold build, especially before Docker builds. Keep concurrent work separate. Use temporary repositories, made-up model responses and local servers by default. Leave the user's running app alone.

For manual debugging, use a real sign-in only when the user explicitly asks for it for that task. Launch `cargo run -p desktop` with `GRATEFUL_HOME` set to a separate folder and let the user sign in through the app. Never copy credentials or capture them in logs or screenshots. Keep automated tests and the scripted `make qa` and `make explore` sessions on fake sign-ins.

## Build and test

`make dogfood` runs the full local loop in a terminal on a graphical Mac. Inside gratefulagents, run the commands separately so each gets only its own permissions. Tests on macOS start sandboxes of their own: use the permission in AGENTS.md unless the command is already allowed. No setup changes are needed.

1. `cargo build --locked --workspace`. For a quick iteration, `cargo check --locked -p <crate>` and `cargo test --locked -p <crate> <filter> -- --nocapture`. For a failure, reduce to one test and use `-- --exact --nocapture --test-threads=1` with its full name. For a debugger, `cargo test --locked -p <crate> --no-run` prints the binaries for `lldb -- <test-binary> <full-name> --exact`. Use a test binary, not the user's desktop process.
2. Run the three checks in AGENTS.md. Do not supply a live `TEST_DATABASE_URL`. `make check` clears it and the test kubeconfig. The workspace includes CLI, local service, provider, sandbox, simulated pod, Git and API contract tests; it does **not** count as a Postgres or Kind run.
3. `dev/postgres cargo test --locked -p server` uses Python 3, `initdb` and `pg_ctl` on PATH, as a non-root user. It creates a socket-only cluster under `/tmp`. For a single suite append e.g. `--test copies`. Check that the contracts actually ran.
4. `make charts` checks the shell scripts and both Helm database options locally. `make perf` times processing a large screenshot.

## See and drive the Mac app

`make qa` is the following command:

```sh
cargo test --locked -p desktop --features driver --test dogfood desktop -- --ignored --exact --nocapture
```

It drives a real window, local service and sandbox. The first task in the temporary calculator project has a scripted provider: read the file, reproduce a test failure, edit, rerun, then review and commit through the UI. Check the printed screenshot directory with `view_image` (including `failure.png` if present). The home, Git history and window are temporary. The screenshots stay in the build directory.

For the user's own terminals beside a run, replace the standalone `desktop` **after** `--test dogfood` above with `terminal`, for several runs side by side with `panes`, for a run without a folder with `plain`, and for HTML pages that the agent shows with `page`. Screenshots leave out the page itself, which macOS draws.

Use `projects` for project notes, approval and review, `workspaces` to create a project and dispatch to another folder, `bare` for a project without files, from choosing its connectors to deleting it, `project_slack` for a project's own Slack, and `cloud_automations` for multiple repositories and schedules. The last two use the in-memory server.

For exploratory QA use `make explore`, or replace the standalone `desktop` **after** `--test dogfood` above with `explore`. Start it with `tty: true` and a short yield time. Send lines with `write_stdin`, checking the JSON replies. For example:

```text
find "label:Folder: calculator"
type "Fix the failing test"
click label:Send
find role:button
click id:changes
resize 810 570
wait 300
screenshot "/absolute/path/in/target/compact.png"
quit
```

Use an actual absolute path, and wait for visible, enabled controls before clicking. Stay in the temporary project. The script is fixed, not a general chatbot. Send `quit` and wait for the process to exit. For provider faults, lost replies and interrupted cloud runs see `crates/desktop/examples/stand_in.rs` and the desktop `cloud` tests.

## See the page for phones

`cargo test --locked -p remote --test page -- --ignored --nocapture` serves it with made-up runs until it is stopped, and prints links to open in a browser. Look at it at the sizes of an iPhone and an iPad. For Settings → Remote in a real window, replace `desktop` **after** `--test dogfood` above with `remote`. With `explore`, open the address it prints in a browser, and paste the link that Settings → Remote copies. A script stands in for Tailscale, so the user's own is left alone.

## Optional checks and delivery

- `make images` needs local Docker Desktop, network and space for development and release images. It builds the server and both runners, and runs the two container tests. `make cluster` needs Docker, Kind, kubectl, Helm and network; it uses a new named cluster, its own kubeconfig and stand-in images. Never point the operator test at an existing cluster: it deletes runners. Both commands clean up owned resources; Docker's build cache and pulled base images may remain.
- `make release` builds local optimized binaries without driver features. Check `git diff --check`, review the diff and new files, and report checks run, skipped or blocked. Nothing here publishes or deploys. Only when requested, use Git and `gh` for the intended branch, PR and checks. CI runs on pushes and pull requests. Pushing `main` publishes a release after CI passes; do not publish or deploy without approval.

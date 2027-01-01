# gratefulagents

A coding agent in Rust. A GPUI desktop app runs it on a Mac, or hands runs to a server that starts one Kubernetes pod for each.

- `crates/runner-core`: the agent's loop, its tools, the sandbox, the reviewer and ChatGPT, Claude Code or GitHub Copilot (through `rig-core`). Runs on the Mac and in pods.
- `crates/service`: runs on this Mac, in SQLite.
- `crates/remote`: the web app for phones and tablets, which `service` serves. Its page is TypeScript and React, in `crates/remote/web`.
- `crates/api`: the types that the server, its clients and pods share, the client, and the tests any server has to pass (`contract.rs`).
- `crates/server` (Postgres) and `crates/operator` (kube-rs): the cloud, in one process.
- `crates/runner`: the command line, and what runs in a pod.
- `crates/desktop`: the app.

## Decisions
- The user's own ChatGPT, Claude Code and GitHub Copilot subscriptions. A run's model picks its sign-in and protocol. All use our own loop. See [the API comparison](PROVIDERS.md).
- No modes: the agent works by itself in its sandbox, a reviewer model decides when it wants to go further, and the user is asked only when the reviewer says so or cannot decide.
- GitHub repository access through a token, separate from Copilot OAuth.
- SQLite on the Mac and Postgres in the cloud, behind the same behaviour.
- Secrets never pass through the model, an event, a log or a command's arguments.

## Code
- Small, plain names. Comments say why, in few words. No abstraction for one use, no new dependency without need, and `cargo add` for one that is needed.
- What the user reads is plain English, and says what happens to them.
- Saved events and migrations are kept for good: new fields have defaults, and a migration that was released is never edited.

## Checks
Run these before you say that something is done, and report what they said:

    cargo fmt --check
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo test --workspace

- Automated tests use a made-up model and servers, never a real sign-in, token or repository.
- For manual debugging, use a real sign-in only when the user explicitly asks for it for that task. Let the user sign in through the app.
- The tests start sandboxes of their own, which no sandbox allows inside it. In gratefulagents, run `cargo test` with `sandbox_permissions` set to `no_sandbox`. The reviewer decides, and the user can allow it for good.
- Without `TEST_DATABASE_URL` the database suites are ignored. `dev/postgres cargo test --locked -p server` runs them on a fresh, private Postgres and removes it afterward.
- In tests import only what is needed from `gpui_kit`, as its `test` macro hides Rust's.
- The phone's page is committed as built, in `crates/remote/src/page`, so that cargo needs no Node. Never edit it there. After a change in `crates/remote/web`, run `npm ci --ignore-scripts` once and then `npm run check && npm test && npm run build` in it, and commit what that built too. CI builds it again and compares.
- CI runs on branch pushes, pull requests and by hand. Only a passing push to `main` in `gratefulagents/gratefulagents` publishes a tag, the Mac app and the container images. All of it is built on Linux, as GitHub often has no Mac free. The tests on a Mac run apart, in `mac.yml`: a release waits for them and stops if they fail, but goes out if GitHub finds no Mac. The user can also publish from their own Mac with `deploy/release`.
- `deploy/mac/build` builds the Mac app on Linux without Apple's SDK, which may only be used on Macs. An Apple framework that the app didn't use before needs a line there, and a new version of GPUI a new header (see `deploy/mac/rustc`). CI's `desktop` job fails until then.

## Working on gratefulagents from gratefulagents
`make help` lists the local checks. `make dogfood` runs them together on a graphical Mac. For the exact commands to run separately in the harness, debugging, and how to inspect the app without touching the user's data, see [the dogfood skill](.agents/skills/dogfood/SKILL.md).

## The app
`cargo run -p desktop` starts `gratefulagents` with the user's own data. To try something, set `GRATEFUL_HOME` to a folder of your own. Runs on this Mac work in a process apart from the window, `gratefulagents-background`, which the app starts and which goes on after it quits; it ends by itself a minute after nothing works and no app is open, or stop it by its process id. Opening a newer build once is enough to replace it: it hands over as soon as nothing works, even with no app open by then. With `--features driver`, `GPUI_KIT_DRIVER=stdin` takes commands such as `click "label:New run"`, `type "text"` and `screenshot /path.png`.

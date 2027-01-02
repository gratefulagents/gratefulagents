//! What goes on beside a run and around it: its subagents, which can be told
//! something and stopped, the commands it left running, a pull request, and the
//! project and automations that runs are part of.

use std::collections::HashMap;
use std::time::Duration;

use api::Status;
use api::automation::{Action, Occurrence};
use remote::{Automation, Decision, Pin, Project, Run};
use runner_core::commands::STOPPED_BY_USER;
use runner_core::event::{Call, Event, Outcome, Sender, ToolStatus};
use runner_core::subagents::{Choice, TOOL};
use runner_core::{claude, project};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::common::{Did, Memory, call, now, reply, run, shell};
use crate::{DAY, HOUR, MINUTE, SECOND, failed, finished, read, result};

/// The run that has them.
pub const TEAM: &str = "team";
/// What it left running, each with what it goes on as.
const SERVER: (&str, &str, u32) = ("server", "npm run dev", 3);
const TESTS: (&str, &str, u32) = ("watch", "npm test -- --watch payment", 4);

const REPORT: &str =
    "Each of the 9 fields has a label now, and what is wrong with one is read out \
with it.

- `AddressForm.tsx` ties each error to its field
- the postcode is checked once you leave it, not at every letter

The country list still has no search, which takes a while with 249 countries.";

fn asks(id: &str, description: &str, task: &str) -> Call {
    call(id, TOOL, json!({"description": description, "task": task}))
}

/// How the call `id` that asked for a subagent is answered at once.
fn started(id: &str) -> Event {
    Event::ToolResult {
        call_id: id.into(),
        status: ToolStatus::Running,
        output: "Started.".into(),
        images: Vec::new(),
        subagent: Some(Choice {
            model: claude::DEFAULT_MODEL.into(),
            effort: Some("medium".into()),
        }),
        page: None,
    }
}

/// What the subagent of the call `id` saved.
fn of(id: &str, event: Event) -> Event {
    Event::Subagent {
        call_id: id.into(),
        event: Box::new(event),
        from: Sender::Itself,
    }
}

fn left(id: &str, printed: &str, session: u32) -> Event {
    let output = format!("{printed}\n[still running, session_id {session}]");
    result(id, ToolStatus::Running, &output)
}

fn named(id: &str, command: &str, name: &str) -> Call {
    call(
        id,
        "shell",
        json!({"command": command, "description": name}),
    )
}

pub fn samples(memory: &Memory) {
    let now = now();
    let address = "Go through the address form of the checkout with a screen reader. Every field \
                   needs a label, and what is wrong with one has to be read out with it.";
    let payment = "Go through the payment step with a screen reader and only a keyboard. Do not \
                   touch the code of the payment provider.";
    let summary = "Have the order summary read out what changed when a coupon is used.";
    let tests = "Write a test for each step that goes through it with only a keyboard.";
    let pull =
        "gh pr create --title 'Label every field of the address form' --body-file /tmp/pr.md";
    let events = [
        Event::user(
            "Make the checkout work with a screen reader. Look at each step of it, and open a pull \
             request once something is good.",
        ),
        reply(
            "I'll have each step looked at by itself, all at the same time.",
            vec![
                named(SERVER.0, SERVER.1, "Serve the shop"),
                asks("address", "check the address form", address),
                asks("payment", "check the payment step", payment),
                asks("summary", "fix the order summary", summary),
                asks("tests", "test each step with a keyboard", tests),
            ],
        ),
        left(SERVER.0, "  VITE v8.4.6  ready in 412 ms", SERVER.2),
        started("address"),
        started("payment"),
        started("summary"),
        started("tests"),
        of("address", Event::user(address)),
        of("payment", Event::user(payment)),
        of("summary", Event::user(summary)),
        of(
            "address",
            reply(
                "",
                vec![
                    read("a1", "src/checkout/AddressForm.tsx"),
                    read("a2", "src/checkout/Field.tsx"),
                ],
            ),
        ),
        of(
            "payment",
            reply(
                "I'll look at how the step is built, then go through it.",
                vec![read("p1", "src/checkout/PaymentStep.tsx")],
            ),
        ),
        of(
            "address",
            result("a1", ToolStatus::Ok, "export function AddressForm() {"),
        ),
        of(
            "address",
            result("a2", ToolStatus::Ok, "export function Field() {"),
        ),
        of(
            "payment",
            result("p1", ToolStatus::Ok, "export function PaymentStep() {"),
        ),
        of("payment", reply("", vec![shell(TESTS.0, TESTS.1)])),
        of(
            "payment",
            left(TESTS.0, "✓ payment.test.tsx (6 tests)", TESTS.2),
        ),
        of(
            "summary",
            failed("the model provider is overloaded. Send a message to go on."),
        ),
        of("address", reply(REPORT, vec![])),
        of("address", finished(Outcome::Done)),
        reply(
            "The address form is good, so that goes out on its own.",
            vec![shell("pull", pull)],
        ),
        result(
            "pull",
            ToolStatus::Ok,
            "https://github.com/example/storefront/pull/214\n",
        ),
        reply("I'll go on once the others are through.", vec![]),
        finished(Outcome::Done),
    ];
    let (count, every) = (events.len() as i64, 14 * SECOND);
    let events = (0..).zip(events);
    let events = events.map(|(at, event)| (event, Some(now - (count - at) * every)));
    let team = Run {
        title: "Make the checkout work with a screen reader".into(),
        project: "storefront".into(),
        folder: "~/code/storefront".into(),
        model: "gpt-6.2-sol".into(),
        updated_at: now,
        commands: vec![SERVER.1.into(), TESTS.1.into()],
        ..run(TEAM)
    };
    memory.add_timed(team, events.collect());
    memory.prints(TEAM, SERVER.0, "  VITE v8.4.6  ready in 412 ms\n");
    let watched =
        "\u{1b}[32m✓\u{1b}[0m payment.test.tsx (6 tests) 212 ms\n\nWaiting for changes…\n";
    memory.prints(TEAM, TESTS.0, watched);

    let start = |id: &str, prompt: &str| {
        let arguments = json!({"workspace": "~/code/storefront", "prompt": prompt});
        call(id, project::START, arguments)
    };
    let lead = Run {
        title: "Get the shop ready for June".into(),
        status: Status::Done,
        updated_at: now - 8 * MINUTE,
        commands: Vec::new(),
        ..memory.listed(TEAM)
    };
    let events = vec![
        Event::user("What is left until everyone can use the shop?"),
        reply(
            "The checkout is what stands in the way most, so I start with that.",
            vec![
                start("one", "Make the checkout work with a screen reader."),
                call(
                    "two",
                    project::REMEMBER,
                    json!({"text": "Labels before colours."}),
                ),
            ],
        ),
        result("one", ToolStatus::Ok, "Started."),
        result("two", ToolStatus::Ok, "Saved."),
        reply(
            "One run is at the checkout now. After that come the **search** and the **product \
             pages**, which are less work.",
            vec![],
        ),
        finished(Outcome::Done),
    ];
    memory.add(
        Run {
            id: "lead".into(),
            ..lead
        },
        events,
    );
    memory.keep(projects(), automations());
}

fn projects() -> Vec<Project> {
    let own = |all: &[&str]| all.iter().map(|one| one.to_string()).collect();
    let decision = |text: &str, run: Option<&str>| Decision {
        text: text.into(),
        run: run.map(str::to_owned),
    };
    let pin = |to: &str, name: Option<&str>| Pin {
        to: to.into(),
        name: name.map(str::to_owned),
    };
    vec![
        Project {
            id: "shop".into(),
            name: "Northwind shop".into(),
            folders: own(&["~/code/storefront", "~/code/client"]),
            runs: own(&[TEAM, "long", "old-2", "old-3"]),
            coordinator: Some("lead".into()),
            brief: "By June everyone can use the shop, also with only a keyboard or a screen \
                    reader. Keep each pull request small enough to read in one go, and leave the \
                    code of the payment provider alone."
                .into(),
            decisions: vec![
                decision(
                    "Labels come before colours, as more people need them.",
                    Some("lead"),
                ),
                decision("`Field` is the only place that draws an error.", Some(TEAM)),
                decision("The country list stays a plain one until autumn.", None),
            ],
            pins: vec![
                pin("docs/accessibility.md", None),
                pin("https://design.example.test/forms", Some("How forms look")),
            ],
        },
        Project {
            id: "calculator".into(),
            name: "Calculator".into(),
            folders: own(&["~/code/calculator"]),
            runs: own(&["working", "failed", "old-6", "old-7"]),
            ..Project::default()
        },
        Project {
            id: "trip".into(),
            name: "Autumn trip".into(),
            brief: "Four days in October, by train.".into(),
            ..Project::default()
        },
    ]
}

fn automations() -> Vec<Automation> {
    let one = |nth: u8, name: &str, prompt: &str, every: &str| Automation {
        id: format!("00000000-0000-4000-8000-{nth:012}"),
        version: 1,
        name: name.into(),
        prompt: prompt.into(),
        every: every.into(),
        folder: Some("~/code/storefront".into()),
        copy: true,
        model: "gpt-6.2-sol".into(),
        effort: Some("medium".into()),
        next_at: Some(now() + 15 * HOUR),
        rests: false,
        problem: None,
        recent: Vec::new(),
    };
    let ran = |run: &str, ago: i64| Occurrence {
        run: run.into(),
        at: now() - ago,
        manual: false,
    };
    vec![
        Automation {
            recent: vec![
                ran("old-0", 3 * DAY),
                ran("old-1", 7 * DAY),
                ran("deleted", 9 * DAY),
            ],
            ..one(
                1,
                "Morning change review",
                "Look at what was changed since yesterday. Say what is likely to break, with the \
                 file and the line, and change nothing.",
                "Every weekday at 09:00",
            )
        },
        Automation {
            problem: Some("The folder ~/code/exporter is not there any more.".into()),
            folder: Some("~/code/exporter".into()),
            next_at: Some(now() + 4 * HOUR),
            ..one(
                2,
                "Overnight test run",
                "Run all tests, and find out why those fail that do.",
                "Every day at 02:00",
            )
        },
        Automation {
            next_at: None,
            copy: false,
            ..one(
                3,
                "Weekly release notes",
                "Write the release notes from what was merged this week.",
                "Every Friday at 16:00",
            )
        },
    ]
}

/// What the one that is at work from the start goes on with, and what its
/// commands print.
pub async fn works(memory: Memory) {
    let files = [
        "CardField.tsx",
        "PayButton.tsx",
        "useFocus.ts",
        "payment.css",
    ];
    let mut served = String::from("  VITE v8.4.6  ready in 412 ms\n");
    for (nth, file) in files.iter().cycle().enumerate() {
        let id = format!("p{}", nth + 2);
        let path = format!("src/checkout/{file}");
        save(&memory, of("payment", reply("", vec![read(&id, &path)])));
        sleep(Duration::from_secs(5)).await;
        save(
            &memory,
            of("payment", result(&id, ToolStatus::Ok, "export {}")),
        );
        served.push_str(&format!("  hmr update /{path}\n"));
        memory.prints(TEAM, SERVER.0, &served);
        sleep(Duration::from_secs(4)).await;
    }
}

fn save(memory: &Memory, event: Event) {
    memory.save_at(TEAM, event, Some(now()));
}

/// Do what a phone wants of its subagents, its commands or an automation, whose
/// `turns` go on by themselves. Returns a run that was started by that.
pub async fn does(
    memory: &Memory,
    turns: &mut HashMap<String, JoinHandle<()>>,
    id: &str,
    did: Did,
) -> Option<String> {
    let mut stop = |call: &str| {
        if let Some(turn) = turns.remove(&format!("{TEAM}/{call}")) {
            turn.abort();
        }
    };
    match did {
        Did::Tell(call, text) => {
            stop(&call);
            let turn = tokio::spawn(answers(memory.clone(), call.clone(), text));
            turns.insert(format!("{TEAM}/{call}"), turn);
        }
        Did::StopSubagent(call) => {
            stop(&call);
            sleep(Duration::from_millis(900)).await;
            save(memory, of(&call, finished(Outcome::Stopped)));
        }
        Did::StopCommand(session) => {
            let all = [SERVER, TESTS];
            let (_, command, _) = all.into_iter().find(|(.., other)| *other == session)?;
            sleep(Duration::from_millis(900)).await;
            memory.set(id, |run| run.commands.retain(|line| line != command));
            let ended = Event::CommandEnded {
                command: command.into(),
                status: ToolStatus::Interrupted,
                how: STOPPED_BY_USER.into(),
                text: format!("Stopped.\n[session_id {session} is over: {STOPPED_BY_USER}]"),
            };
            save(memory, ended);
        }
        Did::Automate(action) => {
            let mut started = None;
            memory.automation(id, |one| match action {
                Action::Run { run } => {
                    one.recent.insert(
                        0,
                        Occurrence {
                            run: run.clone(),
                            at: now(),
                            manual: true,
                        },
                    );
                    started = Some((run, one.name.clone(), one.prompt.clone()));
                }
                Action::Pause => (one.version, one.next_at) = (one.version + 1, None),
                _ => (one.version, one.next_at) = (one.version + 1, Some(now() + 15 * HOUR)),
            });
            let (id, title, prompt) = started?;
            memory.add(
                Run {
                    title,
                    project: "storefront".into(),
                    updated_at: now(),
                    ..run(&id)
                },
                vec![],
            );
            memory.wait(&id, vec![prompt.as_str().into()]);
            return Some(id);
        }
        _ => {}
    }
    None
}

/// The subagent of the call `call` reads `text` once it is through with what it
/// does, and says what it makes of it.
async fn answers(memory: Memory, call: String, text: String) {
    sleep(Duration::from_millis(2500)).await;
    let told = Event::Subagent {
        call_id: call.clone(),
        event: Box::new(Event::user(text)),
        from: Sender::User,
    };
    save(&memory, told);
    sleep(Duration::from_millis(1500)).await;
    let looks = shell("told", "rg -n 'aria-' src/checkout");
    save(
        &memory,
        of(&call, reply("I'll look at that first.", vec![looks])),
    );
    sleep(Duration::from_secs(3)).await;
    let found = "src/checkout/Field.tsx:18: aria-describedby={error && id}";
    save(&memory, of(&call, result("told", ToolStatus::Ok, found)));
    save(
        &memory,
        of(&call, reply("Done. It is in what I report, too.", vec![])),
    );
    save(&memory, of(&call, finished(Outcome::Done)));
}

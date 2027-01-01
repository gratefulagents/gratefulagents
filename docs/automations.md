# Schedule a run

Start a run and ask the agent, for example: **“Every weekday at 9 AM New York time, review the last 24 hours of commits in this project and flag possible regressions. Don’t edit files.”** Check the proposed prompt, schedule and workspace, then choose **Allow** to save it. Nothing is scheduled if you decline.

The automation uses the run’s model and runs on the same Mac or cloud server. Start in the project you want, or use a run without a folder for tasks that don’t need one. In a separate copy, the automation starts from the original repository’s committed files, not this run’s changes.

To set one up by hand, open **Automations** in the sidebar. Choose **New automation** or start from an example. Give it a name, a prompt and a place to work. Choose a schedule and a model, check the next run time, then choose **Create automation**. Saving schedules the first run; **Run now** starts one immediately.

Each run starts a new conversation, except in [a project’s own conversation](#in-a-project). Include enough context for the agent to work without the previous conversation. The usual sandbox, permission checks and model usage limits apply. Use connected services for credentials, not a token in a prompt or repository address.

## Where it runs

- **This Mac** works while the Mac is awake, even after you quit the app. After logging out or restarting the Mac, open gratefulagents to start the background process again. **Separate copy** starts from the current commit (`HEAD`) or a local branch in the top folder of a Git repository. It leaves uncommitted, untracked and ignored files behind. **In the folder** lets the agent change your working files directly.
- **Cloud** appears when you connect a server. The server keeps the schedule and starts runs even if the Mac is off. Choose **Repository** and enter its HTTPS address and branch for a fresh checkout. Pause or delete the schedule before disconnecting if you want it to stop.
- **No folder** starts in a new empty folder at either destination.

### In a project

Open the project’s **Automations** tab to schedule work for it. Runs get the project’s notes and use the connectors you chose for it. Choose one of its folders or repositories, or:

- **No folder** for work that needs none of its files, such as a summary of new issues.
- **Project conversation** to send the prompt to the conversation as your message. It remembers what was said before, and can start runs and message them for what you ask. The first message starts a conversation if there is none. If it is working or needs your answer when the time comes, that time is skipped.

You can also ask a run in the project or the conversation itself, for example: **“Every morning at 9, tell me what needs my attention.”** The conversation can only schedule messages to itself.

While a project is archived, its automations rest and pass over the times that come up. **Run now** still works. Deleting a project deletes those that don’t work in one of its folders or repositories.

## When it runs

Times use a 24-hour clock. The saved time zone follows daylight saving changes, even if you travel or the server runs in UTC. Choose **Custom cron** for five fields: minute, hour, day of month, month and day of week.

| Schedule | Cron |
| --- | --- |
| Every 30 minutes | `*/30 * * * *` |
| Weekdays at 09:00 | `0 9 * * 1-5` |
| Mondays, Wednesdays and Fridays at 17:15 | `15 17 * * 1,3,5` |
| First day of each month at noon | `0 12 1 * *` |

After sleep or downtime, each overdue automation runs once, not once for every missed time. If a previous run is still working, has a command running or needs your answer, the automation skips that time. Open the run to see what it needs.

## Manage a schedule

Select the latest result to open it. The menu beside it lists up to four **Earlier runs**. Other runs stay in the sidebar. If a run couldn't start, check the message on the automation itself, for example if the folder moved.

**Pause** stops future starts without cancelling work in progress. Editing a paused schedule leaves it paused. **Run now** works even while paused and doesn't change the next scheduled time. **Resume** starts with the next future time. **Delete** removes the schedule, not its runs or their files.

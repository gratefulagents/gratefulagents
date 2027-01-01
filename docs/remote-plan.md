# Plan: runs on a phone or iPad

January 1, 2027 · Steps 1 to 3 are built, and step 1 is in use. [The page](#the-page) was made anew since then, and has what the Mac app gained meanwhile: subagents, commands left running, pull requests, undo, projects and automations. Neither that nor steps 2 and 3 were tried on a real iPhone yet: see [Try it](#try-it).

A web app to follow, steer and start runs from an iPhone, an iPad or any browser. **This Mac** and **Cloud** each serve it for their own runs, and neither needs the other.

| | This Mac | Cloud |
| --- | --- | --- |
| Served by | `gratefulagents-background` | The cloud server |
| Address | A private one, through Tailscale | The server's own, over HTTPS |
| Shows | Runs on this Mac | Runs in the cloud |
| Keeps its paired phones in | SQLite, on the Mac | Postgres |
| Works while | The Mac is awake and online | The server is up, also with the Mac off |

The page and its rules are the same code in both, as Slack already is (`crates/slack`). Each place is turned on, paired and turned off by itself. Someone who uses both has two icons on the phone, and a phone paired with one can do nothing in the other. One merged list is left out on purpose: one place would have to hold the sign-in to the other.

## Reaching the Mac without a server

Something has to give the Mac an address. A phone cannot open a laptop from outside the home network by itself, and iOS allows notifications only for pages served over HTTPS. [Tailscale](https://tailscale.com/pricing) solves both and is free for personal use.

1. `gratefulagents-background` listens on one port of `127.0.0.1`, such as 47319, and nowhere else. It already outlasts the app, and stays while remote is on, as it does for Slack. After an update it hands over to the new build once no run is at work, even with no app open.
2. [Tailscale Serve](https://tailscale.com/docs/features/tailscale-serve) gives that port an address such as `https://my-mac.example.ts.net:47319`. Only devices in the user's own Tailscale network can open it, from anywhere. Turning remote on in Settings runs the command, and Settings shows what Tailscale says if something is missing. The number is the same outside, so it replaces nothing else served there, and Tailscale cannot open it to the public: it does that [on ports 443, 8443 and 10000 only](https://tailscale.com/docs/features/tailscale-funnel).
3. Notifications go from the Mac straight to the push service of the phone's browser, which is Apple's for an iPhone. They arrive even while Tailscale is off on the phone. Opening the run needs it.

Left out, and why:

- **The Mac's address at home**, such as `http://192.168.1.20`. Without HTTPS there are no notifications, and the phone's sign-in would cross the network unencrypted.
- **A relay through our cloud server.** The Mac would need the server, and whoever controls the server could command the Mac.
- **A private socket instead of a port.** Tailscale's Mac app [cannot connect to one](https://github.com/tailscale/tailscale/issues/21900).
- **Cloudflare Tunnel** as the default. It works with a domain of your own, but the address is public. Settings could later take any HTTPS address that leads to the port. Quick tunnels are [for testing only](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/do-more-with-tunnels/trycloudflare/).

### Several users of one Mac

Someone may have one user for work and another for themselves, both signed in, and one phone for both. Each turns remote on in their own settings and connects the phone there. They share the Mac's one name in Tailscale, so what tells them apart is the port:

- **Each user has a port of their own**, from 47319 to 47328, and with it an address. The first user of the Mac begins at 47319, the next at 47320 and so on, and takes the next one that is free. It is kept from then on, as phones know it. If something else has it, Settings says so, and turning remote off and on again finds another. Phones from before there were others stay at 47319.
- **The phone stays signed in to both.** Browsers send a cookie to every port of a machine, so each user's has a name of its own. Everything else the page keeps is apart by itself, as are the icons and notifications.
- **The page says whose runs they are**, such as "Alex on Studio Mac", once others have a home on the Mac. The icon on the Home Screen is then called by the user's name.
- **Neither can cut off the other.** Turning remote off ends only the user's own address, and only if the port was theirs.
- **Being at the Mac counts for whoever has the screen.** The other's phone is notified meanwhile.
- **Who is not an administrator needs one, once.** Tailscale lets [only administrators](https://github.com/tailscale/tailscale/issues/22894) change where it leads. Settings then shows a command that an administrator runs in Terminal, and sees by itself that it was done.

## Pairing

1. In Settings → **Remote**, turn it on for **This Mac**, or for **Cloud** from step 4 on, then choose **Connect a device**. That shows a QR code, good once and for 10 minutes. **Cancel** ends it sooner.
2. The phone's camera opens the address. The code comes after a `#`, so it is not sent or logged with the page. The page trades it for a sign-in of this phone's own.
3. The sign-in is a cookie that no script can read. When the user adds the page to the Home Screen, iOS 17.2 and later [copies cookies and nothing else](https://webkit.org/blog/14787/webkit-features-in-safari-17-2/), so the phone stays signed in.
4. Settings lists the paired phones and when each was last seen. **Remove** ends a sign-in at once, with whatever that phone has open. Only a digest of each sign-in is kept.

## What a phone may do

| From the phone | Only in the Mac app |
| --- | --- |
| Follow runs, read conversations, and see which are unread | Always allow, which on the Mac saves a lasting rule |
| Write to a run, also with images, and take that back or have it read at once | Type in secrets |
| Follow each subagent, write to it, rename or stop it | |
| Read what a command left running prints, and stop it | |
| Allow once, or deny | Accounts, tokens, settings and pairing |
| Stop or rename a run | Delete or move a run |
| Undo the last message with what it changed, and redo it | Take back single files, or parts of one |
| Start a run in a folder used before or in a project, or without one | Start the first run in any other folder |
| Choose a run's model and how hard it thinks | Choose what the Mac starts new runs with |
| See what a run changed, and comment on its lines | |
| Commit and push that, and open GitHub's page for a pull request | Write the pull request in the app |
| Open the pull requests a run made | |
| See a project's runs together, and what all of them are told | Add or change a project |
| Have an automation run now, pause it or resume it | Add, change or delete one |
| See how much of each subscription is used | |
| Disconnect itself | Remove other phones |

On the Mac a new run starts only in a folder that had one before or that the user added to a project, or in none. The phone picks from that list, and any other folder is refused. There the run works in the folder itself, or in a separate copy of it as it is now, as in the app. The page begins with what the last run there did, and says when another run is at work in the folder. Without a folder it works in an empty one of its own, which is deleted with it. In the cloud a run starts on a repository used before, or on one typed as `owner/name`.

A commit has only the files the phone was shown, and a push only the commits it was told of. If either changed since, it does nothing and says so. Both wait until the run is done, as in the app. Undoing does too. It first says what goes back and what stays, and does nothing if the run went on meanwhile. An automation that was changed elsewhere has to be looked at again.

The phone chooses the new run's id. If the answer gets lost on the way, sending the same again finds that run rather than making a second one. A copy of a big folder can take a while, and is finished even if the phone is locked meanwhile.

## The page

- **The list** is parted by what it takes from the user: **Needs you**, **Working**, **Unread**, and then by day. A run is its title and one line of what it does or said last. It can be searched, also by folder.
- **Each run is one of the robots in the logo**, whose eyes tell how it is: wide open and amber as it asks, looking around as it works, glad and blue with something new to read, closed once that was read, crossed out if it failed. Words say the same. Amber means that something needs the user, and nothing else.
- **Projects and automations** are above the list. A project leaves only its own runs there, with the start of its brief, and a new run begins in its folder. An automation says when it is next, and shows its last runs.
- **A conversation** has the user's words on the right and the agent's plain. All it did before an answer is one line, such as **Worked for 2m 10s**, which opens. A run with something new opens at the start of its answer.
- **Subagents** are robots too. Each is a card in the conversation, with what it does now or what it found, and opens as a conversation of its own, with a box to write to it. One that is over goes on with what it is told. Once the turn is over, one line stands for all that are done.
- **At the bottom**, where a thumb is, are the message box, whose button stops the run while nothing is written, and above it what else there is: a question, a way to have a failed run go on, who works for it, what it left running, the plan, what changed, and its pull requests. A command opens what it prints, as it does.
- **Changes** come file by file. A tap on a line picks it, and another one all up to there. What the user says about them goes along with their next message. Below them is what comes next: commit, push, a pull request.
- **What to choose from** comes up from the bottom, and can be pulled down again. On a larger screen the list stays beside the run, and on an iPad held sideways the changes do too.
- **Type:** what the app says is in rounded letters, and what people and agents wrote in the system's own. It follows the text size set on the phone, and its light or dark theme.

It takes after what works in the apps of [Cursor](https://cursor.com/blog/ios-mobile-app), [Codex](https://openai.com/index/work-with-codex-from-anywhere), [Claude](https://code.claude.com/docs/en/mobile), [Grok](https://docs.grok.com/build/agents-window/cloud-agent/mobile), [Happy](https://happy.engineering/mobile) and [Orca](https://orca.dev/docs/mobile): lists grouped by need, questions within reach, work folded away, and going from an answer to a commit on the phone. Left out are voice, as the iPhone's keyboard has that, widgets and live activities, which only an app from the App Store can have, and a terminal.

## Notifications

- **What** is told: a run needs an answer, is done, failed, or stopped by itself. With that goes what it says: what it wants to do, what it answered, or why it failed. What the user stopped or moved themselves is no news. The app on the Mac tells the same.
- **Each phone chooses** in its settings whether it is told at all, about which of these, and whether that includes what the run says, as it may show that while it is locked. The Mac sends a first one right away, and another whenever the user asks for one, so they see that they arrive, or read why they do not.
- **Nobody is told what they see anyway.** While the user is at the app on the Mac, the phone stays quiet, and hears of it once nobody touched the Mac for a minute. The app tells the background process both, and nothing more. The page counts the same way: if one is open and touched within 20 seconds, no phone is notified. One that is open but says nothing, as on a phone that was just locked, holds it up for 2 seconds.
- **In the page** a banner at the top says it of a run that is not in view, and opens it. The way back to the list says how many other runs need the user.
- **They stay true.** The app's icon counts the runs that ask or are unread. A notification takes the place of the last one about its run, and takes those of runs along that were answered or read meanwhile, as opening the page does.
- **Late ones:** if the push service cannot be reached, the Mac tries again for up to a day. It gives up once the run goes on, or was answered or read, as the news is old then.
- **A tap** opens the run. There are no buttons to answer with: iOS shows none for a web app, and a question that is cut short is not one to say yes to.

For an iPhone they are [Declarative Web Push](https://webkit.org/blog/16535/meet-declarative-web-push/) messages. iOS 18.4 and later shows these by itself and opens the run, and any other browser hands the same message to the page's worker. If the page was still open out of sight, iOS [only brings it forward](https://bugs.webkit.org/show_bug.cgi?id=268797) and does not say which one was tapped. So the Mac keeps in mind what it told each phone. The page asks which of those the phone shows no more, and opens the run if that is only one. An iPhone also keeps a notification for its first 30 seconds, whatever the page or its worker does, as [others measured](https://github.com/rexdotsh/declarative-web-push/blob/main/docs/findings/2026-10-27-ios.md).

## Safety

- **Off until turned on**, in each place by itself.
- **The phone has routes of its own**, under `/remote`. Its sign-in does nothing on `/v1`, which hands out the GitHub and model tokens. An ingress can publish the phone's routes and leave `/v1` closed.
- **Agents are kept out.** A sandboxed command may connect to any port on this machine, and listen on any that is free. It could try to answer its own run's question, or pose as the web app to collect a phone's sign-in. Both sandbox policies shut all ten ports, those of other users too, as they shut the background process's socket. The stricter one, which commands run under by themselves, also hides the key that Tailscale's Mac app takes orders with: a command could otherwise have it lead phones to itself. Even without that, a port shows no run and takes no request without a phone's sign-in. A command that cannot run in any sandbox is under neither policy: only the reviewer, which is told to, keeps it from the ports and the socket.
- **An answer names its question** by the number of its event, as Slack's buttons do, because a later question can reuse a call's id. A question that asks for secrets, or cannot be shown exactly and in full, can only be denied from the phone.
- **What an agent writes is not trusted.** Replies are made into HTML by the `markdown` crate, which shows raw HTML as text and drops unsafe links. Everything else is set as text. The page may load scripts, pictures and data only from its own address, so a reply cannot send anything elsewhere by itself.
- **Other sites cannot act for the phone.** The cookie is `SameSite=Strict`, and any request the browser does not say comes from the page itself (`Sec-Fetch-Site`) is refused.
- **A phone that is connected to two users of a Mac** sends the sign-in to either along to both, as they share its name. Each takes only its own, and keeps or logs neither. Connect a phone only to users you trust as much.
- **Notifications** say the run's title and what happened, and the start of what the run says unless the user turned that off: it can be a command or part of an answer, and a phone may show it while it is locked. Each is sealed for the one browser that asked for it ([RFC 8291](https://www.rfc-editor.org/rfc/rfc8291)), so the service in between cannot read it. The Mac sends them to the push services of Apple, Google, Mozilla and Microsoft only, whatever address a phone names, and to a phone that was removed no more.

## What gets built

| Where | What |
| --- | --- |
| `crates/remote`, new | The page, the phone's routes, pairing, notifications, and the tests both places have to pass |
| `crates/api` | What counts as news of a run, and how it is told (`News`), so that the app, the Mac and the cloud agree |
| `crates/service` | The Mac's side (`phones`), over SQLite, and the listener in the background process beside Slack's |
| `crates/server` | The cloud's side, over Postgres, and `/v1/remote` for the app's settings |
| `crates/runner-core` | The sandbox rule for the ports. The words for tool calls (`words`), which models there are to choose from (`model`), what is said about changes (`changes`), and how subagents, commands left running and pull requests are told (`told`) moved here from `crates/desktop`, so that app and phone agree |
| `crates/desktop` | Settings → Remote, with the QR code |
| `deploy/chart` | An optional ingress for the phone's routes |

- **One small trait for both places:** watch the runs, watch one, write, answer, stop, start, and so on. `api::Server` has 56 methods, most of them for pods, accounts and settings, so the Mac does not take it on.
- **The phone gets rows, not events.** Saved events carry the provider's own copy of each reply, and long outputs. Rust folds them into what is shown: a message, a reply, one line for a tool call, one for all that was done in a turn that is over, a question, how a turn ended. The rules are then tested with the rest, and little goes over a mobile connection. A long output, a turn's work, a subagent's conversation or what a command prints comes when it is opened, and an image is made smaller before it is sent.
- **The page is written in TypeScript**, in `crates/remote/web`, with [React](https://react.dev), [Tailwind](https://tailwindcss.com) and [Base UI](https://base-ui.com), whose sheets and fields work with a keyboard and a screen reader. It began as plain JavaScript without a build step, which was too little once it had subagents and their conversations. `npm run build` puts it in `crates/remote/src/page`. That is committed, so `cargo` needs no Node, and CI builds it again to see that it is what its source says. A phone loads about 180 KB of it once, and the colours for code, another 50 KB, as it first shows some.
- **Not GPUI**, which runs in browsers too: the app's screens call SQLite, files and processes themselves and are laid out for windows at least 720 points wide. The phone's screens would have to be written either way.
- **Dependencies** of the program: `markdown` and `flate2`, which are in `Cargo.lock` through GPUI's components and `image`, and `qrcodegen`, a small new one for the QR code. Notifications need nothing new: `aws-lc-rs` has the cryptography, `reqwest` sends them.

## Steps

Each step can be used by itself. It ends with the checks in `AGENTS.md` and a look at the page in a browser, at the sizes of an iPhone and an iPad.

1. **Follow and steer runs on this Mac.** Built: pairing, the list of runs, the live conversation, writing, allow once or deny, and stop.
2. **Start and review runs.** Built: new runs, the model and thinking of any run, images, and what a run changed, file by file, with comments, commit and push. Later also what goes on beside a conversation: subagents, commands left running, pull requests, undo, projects and automations.
3. **Notifications.** Built, as [above](#notifications).
4. **Cloud.** The same page from the server, its tab in Settings, and the ingress. With several copies of the server, one sends the notifications, as one listens to Slack now.
5. **Comfort.** Keep the Mac awake while a run works, and start at login.

## Limits

- A sleeping Mac cannot be reached, and closing the lid usually puts it to sleep. The page then says so, rather than showing old runs as live.
- After a restart the app has to be opened once, as for Slack, until step 5.
- It needs iOS or iPadOS 17.2 or later. Notifications need the page to be on the Home Screen, and before 18.4 a tap may open the page rather than the run.
- When a notification was swiped away, the page may open that run the next time it is opened. To a web app on iOS that looks the same as a tap.
- One that is tapped while the page is in front leads nowhere, as iOS does not say it to the page. The banner in the page does.
- The count on the icon changes with the next notification or as the page is opened, not as a run is read on the Mac. iOS takes no message that shows nothing.
- Two users of a Mac need the [Standalone version](https://tailscale.com/docs/concepts/macos-variants) of Tailscale, which is one for the whole Mac. The one from the App Store runs as one user. Both users have to be signed in to the Mac, and have opened the app once since.
- HTTPS certificates are on public record, so the Mac's name in Tailscale can be looked up. Its address stays closed to anyone else.

## Try it

1. Install Tailscale on the Mac, the iPhone and the iPad, and sign in to the same account on each. In its admin page, turn on MagicDNS and HTTPS certificates.
2. In gratefulagents, open Settings (⌘,) → **Remote** and turn it on. If something is missing, it says what, with a link.
3. Choose **Connect a device** and scan the code with the iPhone's camera. In Safari, use Share → **Add to Home Screen**.
4. Tap **What should get done?**, choose a folder or none, a model and how hard it thinks, and write it.
5. Open the page from the Home Screen and choose **Turn on**, or do so in its settings. The iPhone asks once whether to allow notifications, and a first one arrives.

For a second user of the Mac, switch to them without signing the first one out, and do steps 2 and 3 there too. Add that page to the Home Screen as well, which makes a second icon.

Without a phone, a browser shows the page with made-up runs, which answer, ask, fail and have subagents. This prints its address:

```sh
cargo test -p remote --test page -- --ignored --nocapture
```

To change the page, leave that running and have Vite serve its source, with the port from that address. Open what Vite says, with the same `#pair=…` at the end:

```sh
cd crates/remote/web
npm ci --ignore-scripts
MAC=http://localhost:<port> npm run dev
```

Then check it, and build what is committed:

```sh
npm run check && npm test && npm run build
```

Then check what only a real iPhone can show:

- The page opened from the Home Screen is still signed in.
- A reply appears word by word, not all at once at the end.
- The page catches up by itself after the phone was locked for a while.
- The keyboard leaves the message box in view, and a comment's box too.
- A sheet, such as the models, can be pulled down to close it, and its list still scrolls.
- A subagent opens from its card, reads what you write to it while it works, and swiping from the left edge leads back to the run.
- A photo from the library, and one just taken, goes along with a message.
- Swiping from the left edge leads from the changes to the run, and from there to the list.
- A run that was starting as the phone was locked is open when it is unlocked.
- With the phone locked and the app on the Mac not in front, a notification arrives as a run is done, with what it answered. A tap opens that run, both after the page was swiped out of the app switcher and while it was only out of sight.
- The icon says how many runs need you or are unread, and no longer once you read them there.
- With one run open on the phone, a banner in the page tells of another, and no notification comes on top of it.
- With the app in front on the Mac, the phone stays quiet while you use it, and hears of a run a minute after you leave.
- With two users connected, each icon opens the runs of its own user and has that user's name. Both stay signed in, and notifications of the one arrive while the other is at the Mac.

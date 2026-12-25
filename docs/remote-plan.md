# Plan: runs on a phone or iPad

December 24, 2026 · Step 1 is in use. Of step 2, starting runs and choosing their model is built. So are the notifications of step 3. Neither was tried on a real iPhone yet: see [Try it](#try-it).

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

1. `gratefulagents-background` listens on port 47319 of `127.0.0.1` and nowhere else. It already outlasts the app, and stays while remote is on, as it does for Slack.
2. [Tailscale Serve](https://tailscale.com/docs/features/tailscale-serve) gives that port an address such as `https://my-mac.example.ts.net:47319`. Only devices in the user's own Tailscale network can open it, from anywhere. Turning remote on in Settings runs the command, and Settings shows what Tailscale says if something is missing. The number is the same outside, so it replaces nothing else served there, and Tailscale cannot open it to the public: it does that [on ports 443, 8443 and 10000 only](https://tailscale.com/docs/features/tailscale-funnel).
3. Notifications go from the Mac straight to the push service of the phone's browser, which is Apple's for an iPhone. They arrive even while Tailscale is off on the phone. Opening the run needs it.

Left out, and why:

- **The Mac's address at home**, such as `http://192.168.1.20`. Without HTTPS there are no notifications, and the phone's sign-in would cross the network unencrypted.
- **A relay through our cloud server.** The Mac would need the server, and whoever controls the server could command the Mac.
- **A private socket instead of a port.** Tailscale's Mac app [cannot connect to one](https://github.com/tailscale/tailscale/issues/21900).
- **Cloudflare Tunnel** as the default. It works with a domain of your own, but the address is public. Settings could later take any HTTPS address that leads to the port. Quick tunnels are [for testing only](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/do-more-with-tunnels/trycloudflare/).

## Pairing

1. In Settings → **Remote**, turn it on for **This Mac**, or for **Cloud** from step 4 on, then choose **Connect a device**. That shows a QR code, good once and for 10 minutes. **Cancel** ends it sooner.
2. The phone's camera opens the address. The code comes after a `#`, so it is not sent or logged with the page. The page trades it for a sign-in of this phone's own.
3. The sign-in is a cookie that no script can read. When the user adds the page to the Home Screen, iOS 17.2 and later [copies cookies and nothing else](https://webkit.org/blog/14787/webkit-features-in-safari-17-2/), so the phone stays signed in.
4. Settings lists the paired phones and when each was last seen. **Remove** ends a sign-in at once, with whatever that phone has open. Only a digest of each sign-in is kept.

## What a phone may do

| From the phone | Only in the Mac app |
| --- | --- |
| Follow runs and read conversations | Always allow, which on the Mac saves a lasting rule |
| Write to a run, later also with pictures | Type in secrets |
| Allow once, or deny | Accounts, tokens, settings and pairing |
| Stop a run | Delete a run, take changes back, move a run |
| Start a run in a folder used before, or without one | Start the first run in a folder |
| Choose a run's model and how hard it thinks | Choose what the Mac starts new runs with |
| Later, see what a run changed | |

On the Mac a new run starts only in a folder that had one before, or in none. The phone picks from that list, and any other folder is refused. There the run works in the folder itself, or in a separate copy of it as it is now, as in the app. The page begins with what the last run there did, and says when another run is at work in the folder. Without a folder it works in an empty one of its own, which is deleted with it. In the cloud a run starts on a repository used before, or on one typed as `owner/name`.

The phone chooses the new run's id. If the answer gets lost on the way, sending the same again finds that run rather than making a second one. A copy of a big folder can take a while, and is finished even if the phone is locked meanwhile.

## Notifications

- **On** is up to each phone, with the bell above its list. The Mac sends a first one right away, so the user sees that they arrive, or reads why they do not.
- **What** is told is what the app itself tells: a run is done, failed, stopped by itself or needs an answer. What the user stopped or moved themselves is no news.
- **When:** at once, unless the app is in front on the Mac. Then the phone stays quiet if the user goes on there, and hears of it once nobody touched the Mac for a minute. The app tells the background process both, and nothing more.
- **Late ones:** if the push service cannot be reached, the Mac tries again for up to a day. It gives up once the run goes on, as the news is old then.
- **A tap** opens the run. Reading a run on the phone clears what was said of it there.

For an iPhone they are [Declarative Web Push](https://webkit.org/blog/16535/meet-declarative-web-push/) messages. iOS 18.4 and later shows these by itself and opens the run, and any other browser hands the same message to the page's worker. If the page was still open out of sight, iOS [only brings it forward](https://bugs.webkit.org/show_bug.cgi?id=268797) and does not say which one was tapped. The page then opens the run whose notification is gone, if there is only one.

## Safety

- **Off until turned on**, in each place by itself.
- **The phone has routes of its own**, under `/remote`. Its sign-in does nothing on `/v1`, which hands out the GitHub and model tokens. An ingress can publish the phone's routes and leave `/v1` closed.
- **Agents are kept out.** A sandboxed command may connect to any port on this machine, and listen on any that is free. It could try to answer its own run's question, or pose as the web app to collect a phone's sign-in. Both sandbox policies shut the port, as they shut the background process's socket. The stricter one, which commands run under by themselves, also hides the key that Tailscale's Mac app takes orders with: a command could otherwise have it lead phones to itself. Even without that, the port shows no run and takes no request without a phone's sign-in. A command that cannot run in any sandbox is under neither policy: only the reviewer, which is told to, keeps it from the port and the socket.
- **An answer names its question** by the number of its event, as Slack's buttons do, because a later question can reuse a call's id. A question that asks for secrets, or cannot be shown exactly and in full, can only be denied from the phone.
- **What an agent writes is not trusted.** Replies are made into HTML by the `markdown` crate, which shows raw HTML as text and drops unsafe links. Everything else is set as text. The page may load scripts, pictures and data only from its own address, so a reply cannot send anything elsewhere by itself.
- **Other sites cannot act for the phone.** The cookie is `SameSite=Strict`, and any request the browser does not say comes from the page itself (`Sec-Fetch-Site`) is refused.
- **Notifications** say the run's title and what happened, never a command or code. Each is sealed for the one browser that asked for it ([RFC 8291](https://www.rfc-editor.org/rfc/rfc8291)), so the service in between cannot read it. The Mac sends them to the push services of Apple, Google, Mozilla and Microsoft only, whatever address a phone names, and to a phone that was removed no more.

## What gets built

| Where | What |
| --- | --- |
| `crates/remote`, new | The page, the phone's routes, pairing, notifications, and the tests both places have to pass |
| `crates/api` | What counts as news of a run (`news`), so that the app, the Mac and the cloud agree |
| `crates/service` | The Mac's side (`phones`), over SQLite, and the listener in the background process beside Slack's |
| `crates/server` | The cloud's side, over Postgres, and `/v1/remote` for the app's settings |
| `crates/runner-core` | The sandbox rule for the port. The words for tool calls (`words`) and which models there are to choose from (`model`) moved here from `crates/desktop`, so that app and phone agree |
| `crates/desktop` | Settings → Remote, with the QR code |
| `deploy/chart` | An optional ingress for the phone's routes |

- **One small trait for both places:** watch the runs, watch one, write, answer, stop, start, and so on. `api::Server` has 56 methods, most of them for pods, accounts and settings, so the Mac does not take it on.
- **The phone gets rows, not events.** Saved events carry the provider's own copy of each reply, and long outputs. Rust folds them into what is shown: a message, a reply, one line for a tool call, a question, how a turn ended. The rules are then tested with the rest, and little goes over a mobile connection. A long output comes when it is opened.
- **The page is plain HTML, CSS and JavaScript**, compiled into the program, with no npm and no build step. GPUI runs in browsers too, but the app's screens call SQLite, files and processes themselves and are laid out for windows at least 720 points wide. The phone's screens would have to be written either way.
- **Dependencies:** `markdown`, which is in `Cargo.lock` through GPUI's components, and `qrcodegen`, a small new one for the QR code. Notifications need nothing new: `aws-lc-rs` has the cryptography, `reqwest` sends them.

## Steps

Each step can be used by itself. It ends with the checks in `AGENTS.md` and a look at the page in a browser, at the sizes of an iPhone and an iPad.

1. **Follow and steer runs on this Mac.** Built: pairing, the list of runs, the live conversation, writing, allow once or deny, and stop.
2. **Start and review runs.** Built: new runs, and the model and thinking of any run. To come: pictures, and what a run changed, file by file.
3. **Notifications.** Built, as [above](#notifications).
4. **Cloud.** The same page from the server, its tab in Settings, and the ingress. With several copies of the server, one sends the notifications, as one listens to Slack now.
5. **Comfort.** Keep the Mac awake while a run works, and start at login.

## Limits

- A sleeping Mac cannot be reached, and closing the lid usually puts it to sleep. The page then says so, rather than showing old runs as live.
- After a restart the app has to be opened once, as for Slack, until step 5.
- It needs iOS or iPadOS 17.2 or later. Notifications need the page to be on the Home Screen, and before 18.4 a tap may open the page rather than the run.
- When a notification was swiped away, the page may open that run the next time it is opened. To a web app on iOS that looks the same as a tap.
- HTTPS certificates are on public record, so the Mac's name in Tailscale can be looked up. Its address stays closed to anyone else.

## Try it

1. Install Tailscale on the Mac, the iPhone and the iPad, and sign in to the same account on each. In its admin page, turn on MagicDNS and HTTPS certificates.
2. In gratefulagents, open Settings (⌘,) → **Remote** and turn it on. If something is missing, it says what, with a link.
3. Choose **Connect a device** and scan the code with the iPhone's camera. In Safari, use Share → **Add to Home Screen**.
4. Tap **New run**, choose a folder or none, a model and how hard it thinks, and say what should get done.
5. Open the page from the Home Screen and choose **Turn on**, or tap the bell. The iPhone asks once whether to allow notifications, and a first one arrives.

Then check what only a real iPhone can show:

- The page opened from the Home Screen is still signed in.
- A reply appears word by word, not all at once at the end.
- The page catches up by itself after the phone was locked for a while.
- The keyboard leaves the message box in view.
- The folder, the model and the thinking open the iPhone's own menus.
- A run that was starting as the phone was locked is open when it is unlocked.
- With the phone locked and the app on the Mac not in front, a notification arrives as a run is done. A tap opens that run, both after the page was swiped out of the app switcher and while it was only out of sight.
- With the app in front on the Mac, the phone stays quiet while you use it, and hears of a run a minute after you leave.

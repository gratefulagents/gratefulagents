// Getting around. Every screen has an address, so that the phone's own way
// back works and a notification can name a run. The `back` of a step in the
// history is the address one step before it, where it was opened from.

let show = () => {};
/** Whether the way back that is under way was tapped on the page. */
let tapped = false;

/** Have `take` show what is open whenever that changes. It hears whether the
    user got there by a tap on the page, rather than by the phone's own way
    back, which moves the screen itself. */
export function onMove(take) {
  show = take;
  addEventListener("popstate", () => {
    const was = tapped;
    tapped = false;
    show(was);
  });
}

/** What is open: the run with that id or a "new" one, if any, and whether that
    is its changes. */
export function open() {
  const [, run = null, changes] = location.hash.match(/^#\/([\w-]+)(\/changes)?$/) ?? [];
  return { run, changes: !!changes };
}

/** Go on to `to`, or have it take the place of what is open. */
export function go(to, instead = false) {
  if (instead) history.replaceState({ ...history.state, over: false }, "", to);
  else history.pushState({ back: location.hash || "#/" }, "", to);
  show(true);
}

/** Go back to `to`, whether or not that is where this was opened from. */
export function leave(to) {
  if (history.state?.back !== to) return go(to, true);
  tapped = true;
  history.back();
}

/** Take a step for what is shown over the page, as phones have a gesture to
    go back from it. */
export const step = () => history.pushState({ ...history.state, over: true }, "");

/** That is over, so its step is taken back unless it was already. Where
    browsers can, they skip those that were taken in what was shown. */
export function unstep() {
  if (history.state?.over) (window.navigation ?? history).back();
}

/** Have `link` open what it is to right here. */
export function leads(link, instead = () => false) {
  link.addEventListener("click", (event) => {
    if (event.metaKey || event.ctrlKey || event.shiftKey) return;
    event.preventDefault();
    go(link.hash, instead());
  });
}

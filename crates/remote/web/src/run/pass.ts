// Sending what the user wrote, which is shown apart until the Mac tells of it.

import { at, type Conversation } from "../converse.ts";
import { isAway, tell } from "../net.ts";
import { type Store, store } from "../store.ts";
import type { Shown } from "../talk.ts";
import { many, visible } from "../words.ts";
import { send, type Written } from "../writing.ts";

/** How long a message with images may take to get there. */
export const SENDING = 120_000;
/** The Mac tells of one right away, or never if the run was deleted. */
const TOLD = 3_000;

/** Do `act`, which sends what `words` says. */
async function sending(sent: Store<string>, words: string, act: () => Promise<unknown>) {
  sent.set(words);
  try {
    await act();
  } catch (error) {
    sent.set("");
    if (!isAway(error)) throw error;
    throw new Error("That may not have arrived. If it isn’t above in a moment, send it again.");
  }
  setTimeout(() => sent.get() === words && sent.set(""), TOLD);
}

export function pass({ id, sent }: Conversation, message: Written) {
  const { text, images, comments } = message;
  const words = text || many(images.length || comments.length, images.length ? "image" : "comment");
  return sending(sent, words, () => tell(`${at(id)}/messages`, message, SENDING));
}

/** Send all that is written to the run of `conversation`. */
export const sendTo = (conversation: Conversation) => send(conversation.id, (message) => pass(conversation, message));

// A subagent reads what it is told once it is done with what it does. Until
// then nobody but this page knows of it.

/** What one was told, and the last row that was there by then. */
type Untold = { text: string; after: number };

/** What subagents have not read yet, by "<run>/<subagent>". */
export const unread = store<ReadonlyMap<string, Untold[]>>(new Map());

const know = (to: string, all: Untold[]) => unread.set(new Map(unread.get()).set(to, all));

/** Tell the subagent of `conversation` what is written to it. */
export function tellIt({ id, subagent, sent, talk }: Conversation) {
  const to = `${id}/${subagent}`;
  return send(to, async ({ text }) => {
    const after = Math.max(0, ...talk.get().rows.map(({ key }) => key));
    await sending(sent, text, () => tell(`${at(id)}/subagents/${subagent}/messages`, { text }));
    know(to, [...(unread.get().get(to) ?? []), { text, after }]);
    sent.set("");
    // It may have read it by now.
    wasRead(to, talk.get().rows);
  });
}

/** Forget what is in its conversation by now, and so was read. */
export function wasRead(to: string, rows: Shown[]) {
  const all = unread.get().get(to);
  if (!all?.length) return;
  const isThere = ({ text, after }: Untold) =>
    rows.some(({ key, row }) => key > after && row.is === "said" && row.text.trim() === visible(text));
  const left = all.filter((one) => !isThere(one));
  if (left.length < all.length) know(to, left);
}

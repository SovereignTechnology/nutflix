/**
 * Step 3 of NFX-10 §6.10 "Starting from a manifest", as a loop: the levels peers name, probed,
 * and with no origin the master playlist too, before the player starts.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

/** What `untilStartable` is given. */
export interface StartStep {
  /** The levels peers name now, each verified by its playlist and init; null when none is. */
  pick: () => Promise<string[] | null>;
  /**
   * Whether the master playlist verifies, from the session's tiers. With peers alone it may take
   * as long as peers do: it is asked beside the probes, one at a time, never awaited by them.
   */
  master: () => Promise<boolean>;
  /** Wait for more peers: offer to more of the video room, until a new peer, 10 s, or `wake` aborts. */
  more: (wake: AbortSignal) => Promise<void>;
  /** Peers alone (no origin, or `peers-only`): wait for peers for as long as it takes, instead of giving up. */
  forever: boolean;
  /** Throws when the session was aborted. */
  check: () => void;
  log: (m: string) => void;
}

/**
 * The levels to offer, or null when none verified and the page has an origin to fall back on.
 * With an origin, what `pick` gives is taken as it is: hls.js then loads the master playlist
 * through the tiers, which rescue it over HTTPS. With peers alone nothing could rescue it, so
 * the page goes on only once the master playlist and a level have both verified (§6.10: it
 * stays in step 3). The master playlist is asked for meanwhile, and the levels probed again
 * whenever a new peer is ready or 10 s have passed, and once more when the master playlist
 * has come: the levels offered are those peers name then, not those they named when the wait
 * began.
 */
export async function untilStartable(o: StartStep): Promise<string[] | null> {
  // Set by the master playlist's answer, which comes in its own time (hence the casts: no
  // narrowing from the initial values holds across the awaits below).
  let master = false as boolean;
  let asking = null as Promise<void> | null;
  const askMaster = (): Promise<void> =>
    (asking ??= o.master().then(
      (ok) => {
        master = ok;
        asking = null;
      },
      () => {
        asking = null;
      },
    ));
  for (;;) {
    if (o.forever && !master) void askMaster();
    const chosen = await o.pick();
    o.check();
    if (chosen !== null && (!o.forever || master)) return chosen;
    if (!o.forever) return null;
    if (chosen !== null) o.log(`peers hold ${chosen.join(', ')}, but no peer has sent the master playlist yet`);
    // A new peer, 10 s, or (with a level waiting for it) the master playlist verified: then the
    // levels are picked again.
    const wake = new AbortController();
    const waiting = chosen === null || asking === null ? null : asking.then(() => (master ? undefined : new Promise<void>(() => {})));
    try {
      await Promise.race([o.more(wake.signal), ...(waiting === null ? [] : [waiting])]);
    } finally {
      wake.abort();
    }
    o.check();
  }
}

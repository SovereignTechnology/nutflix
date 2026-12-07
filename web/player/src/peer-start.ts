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
  /** Whether the master playlist verifies now, from the session's tiers. */
  master: () => Promise<boolean>;
  /** Wait for more peers: offer to more of the video room, until a new peer or 10 s. */
  more: () => Promise<void>;
  /** No origin: wait for peers for as long as it takes, instead of giving up. */
  forever: boolean;
  /** Throws when the session was aborted. */
  check: () => void;
  log: (m: string) => void;
}

/**
 * The levels to offer, or null when none verified and the page has an origin to fall back on.
 * With an origin, what `pick` gives is taken as it is: hls.js then loads the master playlist
 * through the tiers, which rescue it over HTTPS. With no origin nothing could rescue it, so the
 * page goes on only once the master playlist and a level have both verified, and otherwise
 * waits for more peers and tries again (§6.10: it stays in step 3).
 */
export async function untilStartable(o: StartStep): Promise<string[] | null> {
  for (;;) {
    const chosen = await o.pick();
    o.check();
    if (chosen !== null) {
      if (!o.forever) return chosen;
      const master = await o.master();
      o.check();
      if (master) return chosen;
      o.log(`peers hold ${chosen.join(', ')}, but no peer has sent the master playlist yet`);
    }
    if (!o.forever) return null;
    await o.more();
    o.check();
  }
}

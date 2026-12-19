/**
 * The file channel as a source of start-up files (NFX-10 §6.10; decision record 0112 point 8):
 * a session's tier between the keep store and HTTP. It holds one `FilePeer` per peer session
 * key (from stream-room connections and the video room alike) and asks them for files the way
 * §6.10 "Choosing peers" says:
 *
 * - one peer at a time per file, the file built from that peer's bytes only; a second peer
 *   joins a request that has had no byte for 2 s, at most 3 at once; a peer that has sent no
 *   byte for 4 s, or (4 s after its first byte) whose channel has carried less than NFX-17
 *   §4.3's floor over the last 4 s (its requests count together, as an HTTP host's do), is
 *   given up on for that file;
 * - after `missing` it moves on; after `busy` too, asking that peer again no sooner than 5 s;
 * - first the peers that delivered a file that verified, then (for a rendition's playlist or
 *   init) the peers whose `have` names the rendition, then the rest at random;
 * - with no peer at all it waits for a first one until `firstPeerWaitMs` after the session
 *   began (`peerWaitMs`, §6.10 "Starting from a manifest"), and after that hands on at once
 *   (null), so a page whose origins rescue it pays that wait once, not per file; a peer whose
 *   `hello` serves nothing does not end that wait. That wait is its deadline in the tiers too:
 *   HTTP joins a file asked of it only `firstPeerWaitMs` after it was asked, or once it hands on;
 * - when every peer has failed a file, it asks for more peers (`morePeers`: the video room
 *   offers, §6.9) and waits for a new one or 10 s, then tries again; a tier that is not the
 *   last with a chance hands on (null) after one such wait;
 * - bytes that do not verify, more than the file may have, or (for a file whose size the hash
 *   list gives) an `end` at any other size, drop the peer for the session (NFX-05 §4, NFX-10
 *   §6.10 "Receiver duties"): its file channel closes, `onMismatch` is told (to close every
 *   other connection to it), and it is never asked again;
 * - every start-up file it delivered, or another tier did (`delivered`), is kept for the
 *   session (at most `CACHE_BYTES`), so hls.js loading a file the session already probed costs
 *   nothing (§6.10 "Starting from a manifest", step 5). Which of them a peer delivered is kept
 *   too: a copy another tier delivered confirms nothing of the peers (`confirm`);
 * - a video-room connection closes 30 s after our last request on it, with none open (§6.9
 *   "Ending a connection"); a stream-room one lives as long as its connection. One file
 *   channel per peer: a stream-room one replaces a video-room one, which closes once idle, but
 *   only once its `hello` says it serves files (bit 0): until then the video-room one goes on
 *   serving, and a stream-room one that serves nothing is closed and displaces nothing.
 *   What a channel said (its `have`) and when it last sent a byte are that channel's: a
 *   replacement starts with neither.
 *
 * Segments are declined: they never travel on the file channel. So is every file it does not
 * hold while no peer is ready and the session is in no video room (`findsPeers` false): its
 * peers then come only from stream rooms, joined once the hash list has verified, and a page
 * with origins must not wait for them. A start-up file it holds is answered all the same. The
 * types are those of
 * ./session-sources.ts's `FileProvider` (structurally: this module needs no more of them).
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */
import type { FileChannelStats } from './api';
import { Meter, RATE_WINDOW_MS, floor } from './fetcher';
import { haveFits, type Have } from './file-channel';
import { type Answer, FilePeer } from './file-peer';

/** What this tier reads of `FileWant` (./session-sources.ts). */
export interface WantLike {
  readonly path: string;
  readonly sha256: string;
  readonly role: string;
  readonly rendition: string | null;
  readonly maxBytes: number;
  /** Its size from the hash list: an `end` at another is a mismatch. Null or absent: none given. */
  readonly size?: number | null;
  readonly lastChance: boolean;
}

export const FILE_CHANNEL_DEADLINE_MS = 4_000;
export const JOIN_AFTER_MS = 2_000;
export const STALL_MS = 4_000;
export const MAX_AT_ONCE = 3;
export const BUSY_WAIT_MS = 5_000;
export const NEW_PEER_WAIT_MS = 10_000;
export const VIDEO_IDLE_MS = 30_000;
/** Start-up files kept for the session, in bytes at most (the hash list may be 16 MiB). */
export const CACHE_BYTES = 48 * 1024 * 1024;

/** Which room a file channel's connection is in. */
export type RoomKind = 'stream' | 'video';


export interface FileChannelProviderOptions {
  /** The hash list's root: asked of each peer in `list` as soon as it is ready. */
  root: string;
  /**
   * How long after the session began a file waits for a first peer, in ms, and how long a file is
   * asked of peers before HTTP is asked too (`deadlineMs`). Default 4000.
   */
  firstPeerWaitMs?: number;
  /** Whether the session finds peers itself (it is in a video room). Default true. */
  findsPeers?: boolean;
  /** Ask for more peers (the video room offers to more of its members). */
  morePeers?: () => void;
  /** Bytes from this peer did not verify: close every connection to it. */
  onMismatch?: (peer: string) => void;
  /**
   * Bytes received, for NFX-17 §4.3's floor and link rate: the session's (./session-sources.ts
   * shares it), so file-channel and HTTP requests make one link rate.
   */
  meter?: Meter;
  log?: (m: string) => void;
  now?: () => number;
  random?: () => number;
  /** For tests: the waits, in ms (`sleep(ms, signal)` resolves early when it aborts). */
  sleep?: (ms: number, signal: AbortSignal) => Promise<void>;
}

const realSleep = (ms: number, signal: AbortSignal): Promise<void> =>
  new Promise<void>((resolve) => {
    if (signal.aborted) return resolve();
    const t = setTimeout(done, ms);
    function done(): void {
      clearTimeout(t);
      signal.removeEventListener('abort', done);
      resolve();
    }
    signal.addEventListener('abort', done, { once: true });
  });

/** A peer's `have` with its indices read as the hash list's rendition ids. */
export interface Named {
  readonly whole: readonly string[];
  readonly part: readonly string[];
}

export class FileChannelProvider {
  readonly name = 'file-channel:';
  /**
   * How long a file is asked of peers before HTTP is asked too (./session-sources.ts): the
   * first-peer wait (`firstPeerWaitMs`, the session's `peerWaitMs`), so an origin gets a file only
   * once peers have had that wait for it, or have failed it (§6.10 "Starting from a manifest").
   */
  readonly deadlineMs: number;
  readonly #o: Required<FileChannelProviderOptions>;
  readonly #firstPeerBy: number;
  /** Channels whose `list` has been answered (`have` or not). */
  readonly #listed = new WeakSet<FilePeer>();
  readonly #peers = new Map<string, FilePeer>();
  /**
   * A stream-room channel whose `hello` has not come yet, by peer, while that peer's video-room
   * channel, which serves or may, is held: it replaces that one only once it says it serves.
   */
  readonly #incoming = new Map<string, FilePeer>();
  readonly #rooms = new Map<string, RoomKind>();
  readonly #cache = new Map<string, Uint8Array>();
  #cached = 0;
  #inFlight = 0;
  #sweep: ReturnType<typeof setInterval> | undefined;
  #destroyed = false;
  readonly stats: FileChannelStats = { peers: 0, files: 0, bytes: 0, videoRoom: false };
  readonly #delivered = new Set<string>();
  /** The files (by sha256) a peer delivered in this session, verified: not those another tier did. */
  readonly #fromPeer = new Set<string>();
  /**
   * Confirmations under way, by sha256: one peer transfer, which every caller asking for that file
   * meanwhile shares. `callers` counts those still waiting; the transfer stops once none is.
   */
  readonly #confirming = new Map<string, { readonly ctl: AbortController; callers: number; readonly done: Promise<boolean> }>();
  readonly #dropped = new Set<string>();
  /** Each channel's `have`: what that channel claimed, never a replacement's. */
  readonly #haves = new WeakMap<FilePeer, Have>();
  /** The hash list's rendition ids in its order, once it verified: what a `have`'s indices name. */
  #renditions: readonly string[] = [];
  /**
   * Channels whose `have` is ignored: it named a rendition, then `missing` came there (not the
   * two-send limit's). By channel: a `have` is the claim of the channel that sent it.
   */
  readonly #haveIgnored = new WeakSet<FilePeer>();
  readonly #busyUntil = new Map<string, number>();
  /** When each channel last sent a byte of any file we asked it for (`now()`). */
  readonly #lastByte = new WeakMap<FilePeer, number>();
  /** Each channel's name in the meter, as an HTTP request's host is there. */
  readonly #hosts = new WeakMap<FilePeer, string>();
  #channels = 0;
  /** The rendition of each media playlist, by sha256 (from the verified hash list). */
  #playlistRendition = new Map<string, string>();
  readonly #newPeer = new Set<() => void>();

  constructor(o: FileChannelProviderOptions) {
    this.#o = {
      firstPeerWaitMs: FILE_CHANNEL_DEADLINE_MS,
      findsPeers: true,
      morePeers: () => {},
      onMismatch: () => {},
      meter: new Meter(),
      log: () => {},
      now: () => Date.now(),
      random: Math.random,
      sleep: realSleep,
      ...o,
    };
    this.#firstPeerBy = this.#o.now() + this.#o.firstPeerWaitMs;
    this.deadlineMs = this.#o.firstPeerWaitMs;
  }

  /** The meter its requests are counted in (`FileChannelProviderOptions.meter`). */
  get meter(): Meter {
    return this.#o.meter;
  }

  /** A file channel of a connection with `peer` in a `room` (./signal-nostr.ts `onFileChannel`). */
  add(peer: string, channel: ConstructorParameters<typeof FilePeer>[1], room: RoomKind = 'stream'): void {
    if (this.#destroyed || this.#dropped.has(peer)) {
      channel.close();
      return;
    }
    const held = this.#peers.get(peer);
    if (held !== undefined && !held.closed) {
      // One per peer. A stream-room channel lives as long as its connection, so it replaces a
      // video-room one, which finishes what it carries; but one that serves, or may (its `hello`
      // has not come), goes on serving until the new one's `hello` says it serves (`#await`). A
      // video-room one replaces a stream-room one whose peer serves nothing there (§6.9: a node
      // serving that `<namespace>:<video-id>` for two creators serves each video in its video
      // room). Any other second channel is closed.
      const was = this.#rooms.get(peer);
      if (room === 'stream' && was === 'video' && (held.flags === null || serves(held))) {
        this.#await(peer, channel);
        return;
      }
      if (!(room === 'stream' && was === 'video') && !(room === 'video' && was === 'stream' && !serves(held))) {
        channel.close();
        return;
      }
      held.closeWhenIdle();
    }
    this.#take(peer, new FilePeer(peer, channel, (why) => this.#o.log(`file channel ${peer.slice(0, 12)}…: ${why}`)), room);
  }

  /** `p` is the peer's channel from now on. */
  #take(peer: string, p: FilePeer, room: RoomKind): void {
    this.#peers.set(peer, p);
    this.#rooms.set(peer, room);
    if (room === 'video' && this.#sweep === undefined) this.#sweep = setInterval(() => this.sweep(), 5_000);
    void p.ready.then(
      () => {
        if (this.#peers.get(peer) !== p) return;
        for (const f of [...this.#newPeer]) f();
        // A request goes only to a peer whose `hello` set its bit (§6.10).
        if (!serves(p)) return;
        void this.#list(p).then((a) => {
          if (a.t === 'have') this.#haves.set(p, a.have);
          this.#listed.add(p);
          if (this.#peers.get(peer) !== p) return;
          for (const f of [...this.#newPeer]) f();
        });
      },
      () => {},
    );
  }

  /**
   * A stream-room channel from a peer whose video-room channel serves, or may: that one goes on
   * serving until this one's `hello` comes. If it serves (bit 0, §6.10) it takes over, and the
   * video-room one closes once idle; if it serves nothing, or never says, it is closed and the
   * video-room one stays. One waits at a time; a second is closed.
   */
  #await(peer: string, channel: ConstructorParameters<typeof FilePeer>[1]): void {
    if (this.#incoming.has(peer)) {
      channel.close();
      return;
    }
    const p = new FilePeer(peer, channel, (why) => this.#o.log(`file channel ${peer.slice(0, 12)}…: ${why}`));
    this.#incoming.set(peer, p);
    const gone = (): boolean => {
      if (this.#incoming.get(peer) !== p) return true;
      this.#incoming.delete(peer);
      return false;
    };
    void p.ready.then(
      () => {
        if (gone()) return;
        if (this.#destroyed || this.#dropped.has(peer) || !serves(p)) {
          if (!this.#destroyed && !this.#dropped.has(peer)) this.#o.log(`file channel ${peer.slice(0, 12)}…: its stream-room channel serves nothing; the video-room one stays`);
          p.close();
          return;
        }
        const old = this.#peers.get(peer);
        if (old !== undefined && !old.closed) old.closeWhenIdle();
        this.#take(peer, p, 'stream');
      },
      () => void gone(),
    );
  }

  /**
   * The channel's `list`, given up on (cancelled) as a `get` is (§6.10 "Choosing peers") when 4 s
   * pass with no byte from the channel, of any file: so a peer that never answers it holds no
   * request open, and its idle video-room channel closes (`sweep`) and may be offered again.
   * An unanswered one names no rendition; the channel still serves files.
   */
  #list(p: FilePeer): Promise<Answer> {
    const ctl = new AbortController();
    const began = this.#o.now();
    void (async (): Promise<void> => {
      while (!ctl.signal.aborted) {
        await this.#o.sleep(1_000, ctl.signal);
        if (ctl.signal.aborted) return;
        if (this.#o.now() - Math.max(began, this.#lastByte.get(p) ?? 0) >= STALL_MS) {
          this.#o.log(`${this.name} list: nothing from ${p.peer.slice(0, 12)}… for 4 s`);
          ctl.abort();
        }
      }
    })();
    return p.list(this.#o.root, ctl.signal).finally(() => ctl.abort());
  }

  /**
   * Whether `peer` has an open file channel that may serve: its `hello` has bit 0 set or has not
   * come yet. The video room offers to no such peer, and does offer to one whose stream-room
   * channel serves nothing (§6.9).
   */
  has(peer: string): boolean {
    const p = this.#peers.get(peer);
    return p !== undefined && !p.closed && (p.flags === null || serves(p));
  }

  /** Whether a file is wanted now (the video room offers only then, §6.9). */
  get wanting(): boolean {
    return this.#inFlight > 0;
  }

  /** Close the video-room channels idle for 30 s with no request open (a timer runs it every 5 s). */
  sweep(): void {
    const now = Date.now();
    for (const [k, p] of this.#peers) {
      if (this.#rooms.get(k) === 'video' && !p.busy && now - p.lastActivity >= VIDEO_IDLE_MS) p.close();
    }
    for (const [k, p] of this.#peers) if (p.closed) this.#forget(k);
    if (![...this.#rooms.values()].includes('video') && this.#sweep !== undefined) {
      clearInterval(this.#sweep);
      this.#sweep = undefined;
    }
  }

  #forget(k: string): void {
    this.#peers.delete(k);
    this.#rooms.delete(k);
  }

  /** Whether a peer delivered the file `sha256` in this session (its bytes verified). */
  fromPeer(sha256: string): boolean {
    return this.#fromPeer.has(sha256);
  }

  /** Resolves once every ready peer has answered `list`, or after `ms`, or when `signal` aborts. */
  async haveFromAll(ms: number, signal: AbortSignal): Promise<void> {
    const until = this.#o.now() + ms;
    for (;;) {
      const waiting = [...this.#peers].some(([k, p]) => this.#live(k) && !this.#listed.has(p));
      const left = until - this.#o.now();
      if (!waiting || left <= 0 || signal.aborted) return;
      await this.#waitForPeer(Math.min(left, 250), signal);
    }
  }

  /**
   * Which of `allowed` peers name (§6.10 "Which levels"): `whole`, those a ready peer's `have`
   * names in `whole`; `part`, the rest that one names in `part`. The page probes `whole` first,
   * then `part`, and offers the verified `whole` ones, or the verified `part` ones when none
   * of those verified.
   */
  levels(allowed: readonly string[]): { whole: string[]; part: string[] } {
    const haves = [...this.haves().values()];
    const whole = allowed.filter((id) => haves.some((h) => h.whole.includes(id)));
    const part = allowed.filter((id) => !whole.includes(id) && haves.some((h) => h.part.includes(id)));
    return { whole, part };
  }

  /**
   * Whether a peer is ready, waiting for a first one until the first-peer wait ends (none when
   * the session finds no peers itself). Meanwhile the session wants files (it holds no level's
   * playlist and init yet), so the video room offers (§6.9), to the peers present now too.
   */
  async firstPeer(signal: AbortSignal): Promise<boolean> {
    if (this.ready > 0 || !this.#o.findsPeers || signal.aborted || this.#destroyed) return this.ready > 0;
    this.#inFlight += 1;
    try {
      this.#o.morePeers();
      while (this.ready === 0 && !signal.aborted && !this.#destroyed) {
        const left = this.#firstPeerBy - this.#o.now();
        if (left <= 0) break;
        await this.#waitForPeer(left, signal);
      }
    } finally {
      this.#inFlight -= 1;
    }
    return this.ready > 0;
  }

  /**
   * Look for peers: offer to more of the video room (§6.9) and wait for a new one, at most `ms`.
   * While starting with no level verified, and while playing, when its channels there may have
   * closed idle since the start.
   */
  async lookForPeers(ms: number, signal: AbortSignal): Promise<void> {
    if (signal.aborted) return;
    this.#inFlight += 1; // what is wanted now is who holds the renditions
    try {
      this.#o.morePeers();
      await this.#waitForPeer(ms, signal);
    } finally {
      this.#inFlight -= 1;
    }
  }

  /** Told of a file another tier delivered (./session-sources.ts): kept, if a start-up file. */
  delivered(want: WantLike, bytes: Uint8Array): void {
    this.#keep(want, bytes);
  }

  #keep(want: WantLike, bytes: Uint8Array): void {
    if (want.role === 'segment' || this.#cache.has(want.sha256) || this.#cached + bytes.byteLength > CACHE_BYTES) return;
    this.#cache.set(want.sha256, bytes);
    this.#cached += bytes.byteLength;
  }

  /**
   * What the verified hash list says: its rendition ids in order (a `have` names them by index)
   * and the rendition each media playlist (by sha256) is of.
   */
  learnHashList(renditions: readonly string[], playlistBySha: ReadonlyMap<string, string>): void {
    this.#renditions = [...renditions];
    this.#playlistRendition = new Map(playlistBySha);
  }

  /** Every ready peer's `have` as rendition ids, not ignored ones: what "Which levels" reads. */
  haves(): Map<string, Named> {
    const out = new Map<string, Named>();
    for (const [k, p] of this.#peers) {
      const h = this.#haves.get(p);
      if (h !== undefined && !this.#haveIgnored.has(p) && this.#live(k)) out.set(k, this.#named(h));
    }
    return out;
  }

  /**
   * A `have`'s indices as rendition ids of the hash list. Nothing before the hash list is known,
   * and nothing for a `have` naming an index past its length (§6.10: ignored).
   */
  #named(h: Have | undefined): Named {
    if (h === undefined || this.#renditions.length === 0 || !haveFits(h, this.#renditions.length)) return { whole: [], part: [] };
    return { whole: h.whole.map((i) => this.#renditions[i]!), part: h.part.map((i) => this.#renditions[i]!) };
  }

  /** Peers ready now. */
  get ready(): number {
    let n = 0;
    for (const k of this.#peers.keys()) if (this.#live(k)) n += 1;
    return n;
  }

  /** The stats now (`MeshStats.files`). */
  snapshot(videoRoom: boolean): FileChannelStats {
    return { ...this.stats, peers: this.ready, videoRoom };
  }

  /**
   * Segments, always; and with no peer ready while the session finds none itself, every file but
   * a start-up file it holds (which `get` answers at once, with no peer).
   */
  declines(want: WantLike): boolean {
    return want.role === 'segment' || (!this.#o.findsPeers && this.ready === 0 && !this.#cache.has(want.sha256));
  }

  /** Close every file channel (the session ended). */
  destroy(): void {
    this.#destroyed = true;
    if (this.#sweep !== undefined) clearInterval(this.#sweep);
    this.#sweep = undefined;
    for (const p of [...this.#peers.values(), ...this.#incoming.values()]) p.close();
    for (const c of this.#confirming.values()) c.ctl.abort();
    this.#confirming.clear();
    this.#peers.clear();
    this.#incoming.clear();
    this.#rooms.clear();
    this.#cache.clear();
    this.#cached = 0;
    for (const f of [...this.#newPeer]) f();
  }

  #live(k: string): boolean {
    const p = this.#peers.get(k);
    return p !== undefined && !p.closed && serves(p) && !this.#dropped.has(k);
  }

  /** The peers to ask for `want`, best first, of those not in `tried`. */
  #order(want: WantLike, tried: ReadonlySet<string>): string[] {
    const now = this.#o.now();
    const rendition = want.rendition ?? (want.role === 'playlist' ? (this.#playlistRendition.get(want.sha256) ?? null) : null);
    const names = (k: string): boolean => {
      const p = this.#peers.get(k);
      if (rendition === null || p === undefined || this.#haveIgnored.has(p)) return false;
      const h = this.#named(this.#haves.get(p));
      return h.whole.includes(rendition) || h.part.includes(rendition);
    };
    // A peer that has sent this file twice on its channel answers `missing` there from now on.
    const keys = [...this.#peers.keys()].filter((k) => this.#live(k) && !tried.has(k) && (this.#busyUntil.get(k) ?? 0) <= now && this.#peers.get(k)?.sentTwice(want.sha256) !== true);
    const rank = (k: string): number => (this.#delivered.has(k) ? 0 : names(k) ? 1 : 2);
    const shuffled = keys.map((k) => ({ k, r: rank(k), x: this.#o.random() }));
    shuffled.sort((a, b) => a.r - b.r || a.x - b.x);
    return shuffled.map((s) => s.k);
  }

  /** Resolves when a new peer is ready, after `ms`, or when `signal` aborts (at once if it has). */
  #waitForPeer(ms: number, signal: AbortSignal): Promise<void> {
    if (signal.aborted) return Promise.resolve();
    const ctl = new AbortController();
    const stop = (): void => ctl.abort();
    this.#newPeer.add(stop);
    signal.addEventListener('abort', stop, { once: true });
    return this.#o.sleep(ms, ctl.signal).finally(() => {
      this.#newPeer.delete(stop);
      signal.removeEventListener('abort', stop);
    });
  }

  async get(want: WantLike, verify: (bytes: Uint8Array) => boolean, signal: AbortSignal): Promise<Uint8Array | null> {
    if (want.role === 'segment' || this.#destroyed) return null;
    // A start-up file held is answered first, with a peer or none (`declines`).
    const held = this.#cache.get(want.sha256);
    if (held !== undefined) {
      if (verify(held)) return held;
      this.#cache.delete(want.sha256);
      this.#cached -= held.byteLength;
    }
    if (this.declines(want)) return null;
    return this.#fromPeers(want, verify, signal);
  }

  /**
   * Whether a peer has delivered the file in this session, asking one for it when none has: the
   * page's own copy may have come over HTTPS, and only a peer's bytes confirm that peers hold a
   * rendition (§6.10 "Which levels": its playlist and init verified "from any peer"). The copy
   * held is left as it is. Once a peer has delivered a file, it is never asked again for this:
   * at most one peer transfer per file confirms it. As a tier that is not the last with a chance,
   * it gives up after one wait for a new peer.
   *
   * Calls for one file while its transfer is under way share it (renditions whose playlists name
   * one init probe it at once): a peer sends it once, which settles every caller still waiting,
   * where separate requests would have it sent twice and then answered `missing` (§6.10's two
   * sends). The first call's `want` and `verify` serve them all: one sha256, one file. Each
   * caller's `signal` is its own: an abort settles that caller false and leaves the transfer to
   * the others, and stops it only when no caller waits any more. A transfer that fails is
   * forgotten, so a later call asks again.
   */
  async confirm(want: WantLike, verify: (bytes: Uint8Array) => boolean, signal: AbortSignal): Promise<boolean> {
    if (this.#fromPeer.has(want.sha256)) return true;
    if (want.role === 'segment' || this.#destroyed || (!this.#o.findsPeers && this.ready === 0)) return false;
    if (signal.aborted) return false;
    const sha = want.sha256;
    let c = this.#confirming.get(sha);
    if (c === undefined) {
      const ctl = new AbortController();
      const done = this.#fromPeers({ ...want, lastChance: false }, verify, ctl.signal).then(
        (got) => got !== null,
        () => false,
      );
      const entry = { ctl, callers: 0, done };
      this.#confirming.set(sha, entry);
      // Settled either way, it is forgotten: success is in #fromPeer, and a failure is retried.
      void done.finally(() => {
        if (this.#confirming.get(sha) === entry) this.#confirming.delete(sha);
      });
      c = entry;
    }
    const shared = c;
    shared.callers += 1;
    return new Promise<boolean>((resolve) => {
      let waiting = true;
      const leave = (ok: boolean): void => {
        if (!waiting) return;
        waiting = false;
        shared.callers -= 1;
        signal.removeEventListener('abort', onAbort);
        resolve(ok);
      };
      const onAbort = (): void => {
        leave(false);
        if (shared.callers === 0) {
          // No one waits for it: the transfer stops, and a later call starts a new one.
          if (this.#confirming.get(sha) === shared) this.#confirming.delete(sha);
          shared.ctl.abort();
        }
      };
      signal.addEventListener('abort', onAbort, { once: true });
      void shared.done.then(leave);
    });
  }

  /** The file from a peer, whatever is held: the waits and rounds `get` describes. */
  async #fromPeers(want: WantLike, verify: (bytes: Uint8Array) => boolean, signal: AbortSignal): Promise<Uint8Array | null> {
    this.#inFlight += 1;
    try {
      const tried = new Set<string>();
      let waited = false;
      while (!signal.aborted && !this.#destroyed) {
        if (this.ready === 0) {
          // No peer yet: wait for one, until the session's first-peer wait ends (or for good
          // when this is the last tier with a chance), asking the video room for more.
          const left = want.lastChance ? NEW_PEER_WAIT_MS : this.#firstPeerBy - this.#o.now();
          if (left <= 0) return null;
          this.#o.morePeers();
          await this.#waitForPeer(left, signal);
          // A peer whose `hello` serves nothing wakes the wait too: what is left of it is waited.
          continue;
        }
        const got = await this.#round(want, verify, signal, tried);
        if (got !== null) {
          this.stats.files += 1;
          this.stats.bytes += got.byteLength;
          this.#fromPeer.add(want.sha256);
          this.#keep(want, got);
          return got;
        }
        if (signal.aborted || this.#destroyed) return null;
        // Every peer has failed it: more peers, a new one or 10 s, then again.
        if (waited && !want.lastChance) return null;
        waited = true;
        this.#o.morePeers();
        await this.#waitForPeer(NEW_PEER_WAIT_MS, signal);
        // A peer tried before may be asked again once a round has passed.
        tried.clear();
      }
      return null;
    } finally {
      this.#inFlight -= 1;
    }
  }

  /** One pass over the peers there are now: null when each has failed or none is left. */
  #round(want: WantLike, verify: (bytes: Uint8Array) => boolean, signal: AbortSignal, tried: Set<string>): Promise<Uint8Array | null> {
    return new Promise<Uint8Array | null>((resolve) => {
      const ctl = new AbortController();
      let running = 0;
      let done = false;
      let lastByte = this.#o.now();
      const finish = (v: Uint8Array | null): void => {
        if (done) return;
        done = true;
        ctl.abort();
        signal.removeEventListener('abort', onAbort);
        resolve(v);
      };
      const onAbort = (): void => finish(null);
      signal.addEventListener('abort', onAbort, { once: true });
      const start = (): boolean => {
        if (done || running >= MAX_AT_ONCE) return false;
        const k = this.#order(want, tried)[0];
        if (k === undefined) return false;
        tried.add(k);
        running += 1;
        void this.#ask(k, want, verify, ctl.signal, () => {
          lastByte = this.#o.now();
        }).then((bytes) => {
          running -= 1;
          if (done) return;
          if (bytes !== null) return finish(bytes);
          if (!start() && running === 0) finish(null);
        });
        return true;
      };
      if (!start()) return finish(null);
      // Every 2 s without a byte from any peer asked: one more joins (at most 3 at once).
      const tick = async (): Promise<void> => {
        while (!done) {
          await this.#o.sleep(JOIN_AFTER_MS, ctl.signal);
          if (done) return;
          if (this.#o.now() - lastByte >= JOIN_AFTER_MS) start();
        }
      };
      void tick();
    });
  }

  /** Ask `k` for `want`: its bytes, verified, or null (and why, in the peer's books). */
  async #ask(k: string, want: WantLike, verify: (bytes: Uint8Array) => boolean, signal: AbortSignal, onByte: () => void): Promise<Uint8Array | null> {
    const p = this.#peers.get(k);
    if (p === undefined) return null;
    const ctl = new AbortController();
    const stop = (): void => ctl.abort();
    signal.addEventListener('abort', stop, { once: true });
    const meter = this.#o.meter;
    const host = this.#hostOf(p);
    // Its id from the meter, which HTTP's requests take theirs from too: never one of theirs.
    const id = meter.request();
    const began = this.#o.now();
    let last = began;
    /** When this request's own first byte came. */
    let own: number | null = null;
    // Given up on after 4 s without a byte from this channel, of this file or of any other: it
    // sends one file at a time, in the order asked, so a `get` queued behind another is waiting,
    // not stalled (NFX-10 §6.10). And, as an HTTP request is (./fetcher.ts), once 4 s have
    // passed since its own first byte, when the channel carried less than NFX-17 §4.3's floor
    // over them: the channel's requests count together, as a host's do. A request queued
    // behind a slow transfer waits for that one to be given up on, or to end.
    const watch = (async (): Promise<void> => {
      while (!ctl.signal.aborted) {
        await this.#o.sleep(1_000, ctl.signal);
        if (ctl.signal.aborted) return;
        const now = this.#o.now();
        const heard = this.#lastByte.get(p) ?? 0;
        // Its own rate over a full window is noted first, so the floor is judged against the
        // link rate as known now (a request alone is never below a quarter of its own rate).
        const full = own !== null && now - own >= RATE_WINDOW_MS;
        if (full) meter.observe(meter.requestRate(id, now), now);
        if (now - Math.max(last, heard) >= STALL_MS) {
          this.#o.log(`${this.name} ${want.path}: nothing from ${k.slice(0, 12)}… for 4 s`);
          ctl.abort();
        } else if (full && meter.hostRate(host, now) < floor(meter.link(now))) {
          this.#o.log(`${this.name} ${want.path}: ${k.slice(0, 12)}… sends below the floor`);
          ctl.abort();
        }
      }
    })();
    let a: Answer;
    try {
      a = await p.get(want.sha256, want.maxBytes, ctl.signal, (n) => {
        last = this.#o.now();
        own ??= last;
        this.#lastByte.set(p, last);
        meter.add(last, n, host, id);
        onByte();
      });
    } finally {
      ctl.abort();
      signal.removeEventListener('abort', stop);
      await watch;
    }
    switch (a.t) {
      case 'file':
        // More bytes than the limit settled `mismatch` already; an `end` before the listed size,
        // or past it, is one too (§6.10 "Receiver duties"), whatever the bytes hash to. The hash
        // list, whose size no list gives, is bounded by its limit alone.
        if (want.size !== undefined && want.size !== null && a.bytes.byteLength !== want.size) {
          this.#drop(k, `${want.path}: ${a.bytes.byteLength} bytes, not the ${want.size} the hash list gives`);
          return null;
        }
        if (!verify(a.bytes)) {
          this.#drop(k, `${want.path}: bytes that do not verify`);
          return null;
        }
        this.#delivered.add(k);
        return a.bytes;
      case 'mismatch':
        this.#drop(k, `${want.path}: more bytes than the file has`);
        return null;
      case 'missing': {
        // Once it has sent the file twice on this channel, its `missing` is the limit's (NFX-10
        // §6.10), which can cross our `cancel`, and says nothing of what the peer holds. Counted
        // on the channel that answered, against the `have` that channel sent: a channel being
        // replaced may still answer, and says nothing of its replacement's.
        if (p.sentTwice(want.sha256)) return null;
        const rendition = want.role === 'playlist' ? (this.#playlistRendition.get(want.sha256) ?? null) : want.role === 'init' ? want.rendition : null;
        const h = this.#named(this.#haves.get(p));
        if (rendition !== null && (h.whole.includes(rendition) || h.part.includes(rendition))) this.#haveIgnored.add(p);
        return null;
      }
      case 'busy':
        this.#busyUntil.set(k, this.#o.now() + BUSY_WAIT_MS);
        return null;
      default:
        return null;
    }
  }

  /** The channel's name in the meter: its requests count together, as an HTTP host's do. */
  #hostOf(p: FilePeer): string {
    let h = this.#hosts.get(p);
    if (h === undefined) {
      h = `${this.name}${++this.#channels}`;
      this.#hosts.set(p, h);
    }
    return h;
  }

  #drop(k: string, why: string): void {
    this.#dropped.add(k);
    this.#o.log(`${this.name} dropped ${k.slice(0, 12)}… for the session: ${why}`);
    this.#peers.get(k)?.close();
    this.#incoming.get(k)?.close();
    this.#incoming.delete(k);
    this.#forget(k);
    try {
      this.#o.onMismatch(k);
    } catch (e) {
      globalThis.reportError?.(e);
    }
  }
}

/** Whether the peer's `hello` has come with bit 0 set: it answers `get` and `list` (§6.10). */
function serves(p: FilePeer): boolean {
  return p.flags !== null && (p.flags & 1) === 1;
}

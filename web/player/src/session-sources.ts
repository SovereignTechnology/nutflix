/**
 * A session's sources (NFX-17 §§4.2-4.3): every origin it knows, what each file is (its size
 * from the hash list, its rendition and media time from the verified playlists), and how far
 * playback is buffered. Every file the session loads, the hash list included, comes through
 * `get`, from whichever source ./fetcher.ts reaches first, one source's bytes per file.
 *
 * Before HTTP come the session's file providers (NFX-10 §7, decision record 0112 point 8), in
 * tiers: the local keep store, then the file channel, then HTTP. Each is asked by the file's
 * HTTP path, told the sha256, role and byte limit the hash list gives it, and answers with
 * bytes it has checked or null; the same check runs again here before anything is used. A tier
 * that answers null hands on to the next at once; one still silent at its deadline is joined by
 * the next, and the first bytes that verify win. The last tier with a chance has no deadline.
 * A file has failed only when every tier has. HTTP is a tier only while `http()` allows it
 * (NFX-10 §7.3: under `peers-only` a page that speaks the file channel asks no origin); the
 * origins are kept meanwhile, for a later switch, which `recheck` brings to the rounds under way.
 * `http()` is asked again before every new HTTP request, so a switch to `peers-only` starts none
 * from then on: not HTTP's turn in a round when it comes, not a second origin joining a request
 * under way. A request under way goes on to its end. HTTP held back so joins the round when
 * `recheck` says it may be asked again, and so does HTTP left out of a round because no origin
 * could be asked then (resting, NFX-17 §4.3), once one can.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

import { ALL_FAILED_WAIT_MS, DEFAULT_MAX_BYTES, type FetchDeps, type FetchResult, type FileSpec, HttpOff, Meter, fetchFile } from './fetcher';
import { type SourceInfo, SourceSet, type Tier } from './sources';

/** What a file is to the hash list (NFX-05 §2), and `hashlist` for the hash list itself. */
export type FileRole = 'hashlist' | 'playlist-master' | 'playlist' | 'init' | 'segment' | 'thumb' | 'subtitle';

/** One file a provider is asked for. */
export interface FileWant {
  /** Its HTTP path: `<root>` for the hash list, `<root>/<content name>` (or `<root>/master.m3u8`) for the rest. */
  readonly path: string;
  readonly root: string;
  /** The sha256 its bytes must have (the root, for the hash list). */
  readonly sha256: string;
  readonly role: FileRole;
  /** The rendition an init or segment belongs to, when a verified playlist said so; else null. */
  readonly rendition: string | null;
  /** The most bytes it may have: its size from the hash list, or the caller's limit. */
  readonly maxBytes: number;
  /**
   * Its size from the hash list (NFX-10 §7.3), or null when the list gives none (the hash list
   * itself): bytes of another length are not this file (§6.10 "Receiver duties": `end` before
   * it is a mismatch, as more bytes are).
   */
  readonly size: number | null;
  /** Whether this provider is the last tier with a chance for it (it has no deadline then). */
  readonly lastChance: boolean;
}

/** A tier before HTTP (NFX-10 §7; decision record 0112 point 8). */
export interface FileProvider {
  /** Its name in logs and in `FetchResult.source`, ending in `:` (`keep:`, `file-channel:`); never a URL. */
  readonly name: string;
  /** How long it is waited for before the next tier starts too, in ms (none when it is the last with a chance). */
  readonly deadlineMs: number;
  /** Whether it declines `want` at once (the file channel declines `segment`). */
  declines?(want: FileWant): boolean;
  /**
   * The file's bytes, which `verify` has accepted, or null when it does not hold them or cannot
   * get them: never a throw for that. Stops, with null, when `signal` aborts, and settles in a
   * time it bounds itself: a round that failed in every tier ends, and is tried again, when the
   * last of them has said so.
   */
  get(want: FileWant, verify: (bytes: Uint8Array) => boolean, signal: AbortSignal): Promise<Uint8Array | null>;
  /** Told of the file's bytes, verified, when another tier (`source`) delivered them. */
  delivered?(want: FileWant, bytes: Uint8Array, source: string): void;
}

/** What `SessionSources` fetches and waits with (tests pass their own). */
export interface SourcesEnv {
  fetch: (url: string, init: RequestInit) => Promise<Response>;
  /** ms */
  now: () => number;
  sleep: (ms: number) => Promise<void>;
}

const browserEnv: SourcesEnv = {
  fetch: (url, init) => fetch(url, init),
  now: () => Date.now(),
  sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
};

const SHA = /^[0-9a-f]{64}$/;

function abortReason(signal: AbortSignal): unknown {
  return signal.reason ?? new DOMException('aborted', 'AbortError');
}

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

/** What is known about a file before it is fetched, by its content name. */
interface Facts {
  size: number | null;
  rendition: string | null;
  mediaTime: number | null;
}

/** The last path element of `url` (a content name such as `<sha256>.m4s`), or null. */
export function lastName(url: string): string | null {
  let path: string;
  try {
    path = new URL(url, 'https://x.invalid/').pathname;
  } catch {
    return null;
  }
  const last = path.split('/').pop() ?? '';
  return last === '' ? null : last;
}

/**
 * Each media segment and init a verified media playlist names, with its duration (`#EXTINF`)
 * or null for an init (`#EXT-X-MAP`), by content name.
 */
export function playlistFiles(text: string): Map<string, number | null> {
  const out = new Map<string, number | null>();
  let duration: number | null = null;
  for (const raw of text.split('\n')) {
    const line = raw.trim();
    if (line.startsWith('#EXTINF:')) {
      const d = Number.parseFloat(line.slice(8));
      duration = Number.isFinite(d) && d > 0 ? d : null;
    } else if (line.startsWith('#EXT-X-MAP:')) {
      const m = /URI="([^"]+)"/.exec(line);
      const name = m ? lastName(m[1] ?? '') : null;
      if (name !== null) out.set(name, null);
    } else if (line !== '' && !line.startsWith('#')) {
      const name = lastName(line);
      if (name !== null) out.set(name, duration);
      duration = null;
    }
  }
  return out;
}

/** Seconds of media buffered ahead of the play position of `el`. */
export function bufferedAhead(el: { buffered: TimeRanges; currentTime: number }): number {
  const t = el.currentTime;
  for (let i = 0; i < el.buffered.length; i++) {
    const start = el.buffered.start(i);
    const end = el.buffered.end(i);
    if (t >= start - 0.1 && t <= end) return end - t;
  }
  return 0;
}

export interface Origin {
  url: string;
  tier?: Tier;
  /** Renditions it is said to serve; null: every one. */
  renditions?: readonly string[] | null;
}

export interface SessionSourcesOptions {
  random?: () => number;
  /** The tiers before HTTP, in order (NFX-10 §7: the keep store, then the file channel). */
  providers?: readonly FileProvider[];
  env?: SourcesEnv;
  /** Whether HTTP may be asked now (default: always). Asked before every new HTTP request. */
  http?: () => boolean;
  /** The meter of NFX-17 §4.3's floor and link rate (default: a new one); a provider may share it. */
  meter?: Meter;
}

export class SessionSources {
  readonly set: SourceSet;
  readonly meter: Meter;
  readonly #facts = new Map<string, Facts>();
  /** What the verified hash list says of each file, by sha256. */
  readonly #files = new Map<string, { role: FileRole; size: number | null }>();
  #master: string | null = null;
  readonly #providers: readonly FileProvider[];
  readonly #env: SourcesEnv;
  readonly #http: () => boolean;
  #buffer: () => number = () => 0;
  #log: (m: string) => void = () => {};
  #reject: (source: string, path: string) => void = () => {};
  #delivered: (source: string) => void = () => {};
  readonly #reported = new Set<string>();
  /** Rounds under way, to tell when HTTP may join them: `http()` may have changed, or a source was added. */
  readonly #replans = new Set<() => void>();
  /** Waits between rounds, to end when `http()` may have changed (`recheck`). */
  readonly #wakes = new Set<() => void>();
  /** The source whose bytes of each start-up file verified first in the session, by path. */
  readonly #first = new Map<string, string>();

  constructor(
    readonly root: string,
    origins: readonly Origin[],
    o: SessionSourcesOptions = {},
  ) {
    this.set = new SourceSet(o.random);
    this.meter = o.meter ?? new Meter();
    this.#providers = [...(o.providers ?? [])];
    this.#env = o.env ?? browserEnv;
    this.#http = o.http ?? (() => true);
    this.add(origins);
  }

  /** Whether `source` (a `FetchResult.source`) is one of the session's providers, not an HTTP source. */
  isProvider(source: string): boolean {
    return this.#providers.some((p) => p.name === source);
  }

  /**
   * Whether HTTP may be asked (`http()`) may have changed: the session's source did. A round under
   * way that left HTTP out asks it too, as the tier after the last provider, once that provider's
   * deadline has passed (it had none while it was the last with a chance) or at once if it has
   * handed on; a wait between rounds ends, so the next round starts now. Nothing changes while
   * `http()` still says no: the last provider keeps waiting without a deadline.
   */
  recheck(): void {
    for (const f of [...this.#replans, ...this.#wakes]) f();
  }

  /**
   * Whether the bytes of the start-up file at `path` came from a provider (the keep store, or a
   * peer over the file channel), not over HTTP: what the session's first copy that verified came
   * from. The providers keep what another tier delivered and answer it again under their own
   * name (the keep store's memory of the play, the file channel's start-up files), so the source
   * of a later answer can be a provider's for bytes that came over HTTP; this cannot.
   */
  fromProvider(path: string): boolean {
    const first = this.#first.get(path);
    return first !== undefined && this.isProvider(first);
  }

  /** Whether a host sent bytes that do not verify: it is out for the session (NFX-05 §4). */
  rejects(url: string): boolean {
    return this.set.rejects(url);
  }

  /**
   * Sources heard of while the session runs (NFX-17 §4.3: it keeps adding them). A round under
   * way that left HTTP out for want of a source it could ask takes HTTP in now, if `http()` says yes.
   */
  add(origins: readonly Origin[]): void {
    if (origins.length === 0) return;
    const infos: SourceInfo[] = origins.map((o) => ({
      url: o.url,
      tier: o.tier ?? 4,
      renditions: o.renditions ?? null,
      firm: o.renditions ?? null,
    }));
    this.set.update(infos, this.#env.now());
    for (const f of [...this.#replans]) f();
  }

  bind(o: {
    buffer?: () => number;
    log?: (m: string) => void;
    reject?: (source: string, path: string) => void;
    /** Told once of each source that delivers a file (for `EndpointWatch.delivered`). */
    delivered?: (source: string) => void;
  }): void {
    if (o.buffer) this.#buffer = o.buffer;
    if (o.log) this.#log = o.log;
    if (o.reject) this.#reject = o.reject;
    if (o.delivered) this.#delivered = o.delivered;
  }

  /** Sizes of the files a verified hash list names, by name. */
  learnSizes(files: Iterable<[string, number | null]>): void {
    for (const [name, size] of files) {
      const held = this.#facts.get(name);
      this.#facts.set(name, { size, rendition: held?.rendition ?? null, mediaTime: held?.mediaTime ?? null });
    }
  }

  /**
   * What a verified hash list says of each file (its `files[]`: sha256, role, size), and its
   * master playlist's sha256: what the providers are told of a file.
   */
  learnFiles(files: Iterable<{ sha256: string; role: string; size: number | null }>, master: string | null): void {
    const roles: readonly string[] = ['playlist-master', 'playlist', 'init', 'segment', 'thumb', 'subtitle'];
    for (const f of files) {
      if (!SHA.test(f.sha256) || !roles.includes(f.role) || this.#files.has(f.sha256)) continue;
      this.#files.set(f.sha256, { role: f.role as FileRole, size: f.size });
    }
    if (master !== null && SHA.test(master)) this.#master = master;
  }

  /** What a provider is told of the file at `path`, or null for a path the hash list does not name (yet). */
  want(path: string, maxBytes: number | undefined, lastChance = false): FileWant | null {
    const root = this.root;
    if (path === root) {
      return { path, root, sha256: root, role: 'hashlist', rendition: null, maxBytes: maxBytes ?? DEFAULT_MAX_BYTES, size: null, lastChance };
    }
    if (!path.startsWith(`${root}/`)) return null;
    const name = path.slice(root.length + 1);
    if (name.includes('/')) return null;
    const dot = name.indexOf('.');
    const sha = name === 'master.m3u8' ? this.#master : dot > 0 ? name.slice(0, dot) : null;
    if (sha === null || !SHA.test(sha)) return null;
    const file = this.#files.get(sha);
    if (file === undefined) return null;
    const rendition = file.role === 'init' || file.role === 'segment' ? (this.#facts.get(name)?.rendition ?? null) : null;
    return { path, root, sha256: sha, role: file.role, rendition, maxBytes: file.size ?? maxBytes ?? DEFAULT_MAX_BYTES, size: file.size, lastChance };
  }

  /** What a verified media playlist of `rendition` says of its files. */
  learnPlaylist(text: string, rendition: string | null): void {
    for (const [name, mediaTime] of playlistFiles(text)) {
      const held = this.#facts.get(name);
      this.#facts.set(name, { size: held?.size ?? null, rendition, mediaTime });
    }
  }

  /**
   * The file at `<source>/<path>`, checked by `verify`, and the source it came from: a
   * provider's name or an origin. With `once`, rejects when every tier has failed it, instead
   * of waiting and trying again.
   */
  async get(
    path: string,
    verify: (bytes: Uint8Array) => boolean,
    signal?: AbortSignal,
    once = false,
    maxBytes?: number,
  ): Promise<FetchResult> {
    const name = path.slice(path.lastIndexOf('/') + 1);
    const facts = this.#facts.get(name);
    const spec: FileSpec = {
      path,
      size: facts?.size ?? null,
      mediaTime: facts?.mediaTime ?? null,
      rendition: facts?.rendition ?? null,
      ...(maxBytes === undefined ? {} : { maxBytes }),
    };
    const deps = (o: boolean): FetchDeps => ({
      sources: this.set,
      meter: this.meter,
      fetch: this.#env.fetch,
      now: this.#env.now,
      sleep: this.#env.sleep,
      bufferAhead: () => this.#buffer(),
      verify,
      log: this.#log,
      onReject: (source) => this.#reject(source, path),
      once: o,
      // Before every new request, a hedge's too: none starts once HTTP may not be asked.
      allowed: () => this.#http(),
    });
    const want = this.#providers.length === 0 ? null : this.want(path, maxBytes);
    let got: FetchResult;
    if (want === null) {
      // No provider can be asked for it: HTTP alone, as before there were providers.
      if (!this.#http()) throw new Error(`${path}: no source may be asked for it (no file over HTTPS now)`);
      got = await fetchFile(spec, deps(once), signal);
    } else {
      got = await this.#tiered(want, spec, verify, deps(true), once, signal);
      if (want.role !== 'segment' && !this.#first.has(path)) this.#first.set(path, got.source);
      for (const p of this.#providers) {
        if (p.name === got.source) continue;
        try {
          p.delivered?.(want, got.bytes, got.source);
        } catch (e) {
          this.#log(`${p.name} ${path}: ${message(e)}`);
        }
      }
    }
    if (!this.isProvider(got.source) && !this.#reported.has(got.source)) {
      this.#reported.add(got.source);
      this.#delivered(got.source);
    }
    return got;
  }

  /** Every tier, again and again (after `ALL_FAILED_WAIT_MS`), until one delivers; with `once`, a single round. */
  async #tiered(
    want: FileWant,
    spec: FileSpec,
    verify: (bytes: Uint8Array) => boolean,
    http: FetchDeps,
    once: boolean,
    signal: AbortSignal | undefined,
  ): Promise<FetchResult> {
    // One start for every round, as `fetchFile` has one for its retries: what a request waited
    // for is part of when its first byte came, never of how fast the bytes came after it.
    const began = this.#env.now();
    for (;;) {
      if (signal?.aborted) throw abortReason(signal);
      const got = await this.#round(want, spec, verify, http, began, signal);
      if (got !== null) return got;
      if (signal?.aborted) throw abortReason(signal);
      if (once) throw new Error(`every source failed ${want.path}`);
      this.#log(`every source failed ${want.path}; trying again in ${ALL_FAILED_WAIT_MS / 1000} s`);
      await new Promise<void>((resolve) => {
        const fin = (): void => {
          signal?.removeEventListener('abort', fin);
          this.#wakes.delete(fin);
          resolve();
        };
        signal?.addEventListener('abort', fin, { once: true });
        // HTTP allowed again (`recheck`): the next round starts now, with it.
        this.#wakes.add(fin);
        void this.#env.sleep(ALL_FAILED_WAIT_MS).then(fin);
      });
      this.set.wake();
    }
  }

  /**
   * One round over the tiers: each provider that does not decline, then HTTP if a source can be
   * asked now. A tier starts when the one before it answers null or reaches its deadline; the first
   * bytes that verify win and stop the rest. Null when every tier has failed.
   */
  #round(
    want: FileWant,
    spec: FileSpec,
    verify: (bytes: Uint8Array) => boolean,
    http: FetchDeps,
    began: number,
    signal: AbortSignal | undefined,
  ): Promise<FetchResult | null> {
    const env = this.#env;
    const providers = this.#providers.filter((p) => {
      try {
        return !p.declines?.(want);
      } catch {
        return false;
      }
    });
    let httpIn = this.#http() && this.set.any(spec.rendition, env.now());
    const tiers: (FileProvider | null)[] = [...providers, ...(httpIn ? [null] : [])];
    if (tiers.length === 0) return Promise.resolve(null);
    const ctl = new AbortController();
    return new Promise<FetchResult | null>((resolve, reject) => {
      let next = 0;
      let running = 0;
      let done = false;
      /**
       * HTTP's turn came, or its last request ended, while `http()` said no: it asked nothing new,
       * and joins the round again once `http()` says yes (`replan`).
       */
      let held = false;
      /** A wake is set for when a source that cannot be asked now can be (`watch`). */
      let watching = false;
      /** When each tier started, and which have ended. */
      const started: number[] = [];
      const answered = new Set<number>();
      const onAbort = (): void => {
        if (done) return;
        done = true;
        this.#replans.delete(replan);
        ctl.abort();
        reject(abortReason(signal!));
      };
      const finish = (r: FetchResult | null): void => {
        if (done) return;
        done = true;
        this.#replans.delete(replan);
        signal?.removeEventListener('abort', onAbort);
        ctl.abort();
        resolve(r);
      };
      // No source can be asked now, but one can later (its rest over, NFX-17 §4.3): look again then.
      const watch = (): void => {
        if (done || watching) return;
        const now = env.now();
        const at = this.set.eligibleAt(spec.rendition, now);
        if (at === null || at <= now) return;
        watching = true;
        void env.sleep(at - now).then(() => {
          watching = false;
          replan();
        });
      };
      // HTTP may join the round now: `http()` may have changed (`recheck`), a source was added, or
      // a rest is over. HTTP held back starts at once: its turn has come. HTTP left out of the
      // round joins as the tier after the last provider: one not started yet is followed by it as
      // any tier is; one started as the last with a chance, with no deadline, is joined once its
      // deadline has passed since it started, or at once if it has handed on. It keeps going
      // meanwhile. While `http()` says no, nothing changes; while no source can be asked, HTTP
      // waits for one (`watch`).
      const replan = (): void => {
        if (done || (httpIn && !held) || !this.#http()) return;
        if (!this.set.any(spec.rendition, env.now())) {
          watch();
          return;
        }
        if (held) {
          held = false;
          tiers.push(null);
          this.#log(`${want.path}: HTTP may be asked again; it joins`);
          startNext();
          return;
        }
        httpIn = true;
        tiers.push(null);
        if (next < tiers.length - 1) return;
        const i = next - 1;
        const prev = tiers[i];
        const wait = prev === undefined || prev === null || answered.has(i) ? 0 : Math.max(0, (started[i] ?? env.now()) + prev.deadlineMs - env.now());
        this.#log(`${want.path}: HTTP may be asked again; it joins${wait > 0 ? ` in ${Math.round(wait)} ms` : ''}`);
        if (wait === 0) {
          startNext();
          return;
        }
        void env.sleep(wait).then(() => {
          if (!done && next === i + 1) startNext();
        });
      };
      if (signal?.aborted) {
        onAbort();
        return;
      }
      signal?.addEventListener('abort', onAbort, { once: true });
      this.#replans.add(replan);
      const run = async (tier: FileProvider | null, last: boolean): Promise<FetchResult | null> => {
        if (tier === null) {
          // Timed from the request's start (`began`), as the providers' answers are: a keep tier
          // waited for first is time the file took, not time its transfer took less.
          const waited = Math.max(0, env.now() - began);
          try {
            const r = await fetchFile(spec, http, ctl.signal);
            return waited === 0 ? r : { ...r, firstByteMs: r.firstByteMs + waited, totalMs: r.totalMs + waited };
          } catch (e) {
            // Its request ended and no new one may start (`peers-only`): it joins again on a switch back.
            if (e instanceof HttpOff && !ctl.signal.aborted) held = true;
            return null;
          }
        }
        try {
          const bytes = await tier.get(last ? { ...want, lastChance: true } : want, verify, ctl.signal);
          if (bytes === null || ctl.signal.aborted) return null;
          // The provider's check, and the session's again: nothing it says is taken on trust. A
          // file of another size than the hash list gives is not this file (NFX-10 §6.10).
          if (!(bytes instanceof Uint8Array) || bytes.byteLength > want.maxBytes || (want.size !== null && bytes.byteLength !== want.size) || !verify(bytes)) {
            this.#log(`${tier.name} ${want.path}: bytes that do not verify, refused`);
            return null;
          }
          const t = env.now();
          return { bytes, source: tier.name, firstByteMs: Math.max(0, t - began), totalMs: Math.max(1, t - began) };
        } catch (e) {
          if (!ctl.signal.aborted) this.#log(`${tier.name} ${want.path}: ${message(e)}`);
          return null;
        }
      };
      /** Tier `i` has ended, with `r`. */
      const ended = (i: number, r: FetchResult | null): void => {
        answered.add(i);
        if (done) return;
        if (r !== null) {
          finish(r);
          return;
        }
        // The newest tier said no: the next one now.
        if (next === i + 1) startNext();
        if (running === 0 && next >= tiers.length) {
          // A source that rested while the providers were asked may be asked now.
          if (!httpIn && this.#http() && this.set.any(spec.rendition, env.now())) {
            httpIn = true;
            tiers.push(null);
            startNext();
            return;
          }
          finish(null);
        }
      };
      const startNext = (): void => {
        if (done || next >= tiers.length) return;
        const i = next++;
        const tier = tiers[i]!;
        const last = i === tiers.length - 1;
        started[i] = env.now();
        if (tier === null && !this.#http()) {
          // HTTP's turn came after a switch to `peers-only` (NFX-10 §7.3): it asks nothing, and is
          // held back until `http()` says yes again. The providers still asked keep going.
          held = true;
          this.#log(`${want.path}: HTTP's turn, but no origin is asked now; held back`);
          ended(i, null);
          return;
        }
        running += 1;
        if (!last && tier !== null) {
          const ms = tier.deadlineMs;
          void env.sleep(ms).then(() => {
            if (done || next !== i + 1) return;
            this.#log(`${tier.name} ${want.path}: nothing within ${ms} ms; the next tier too`);
            startNext();
          });
        }
        void run(tier, last).then((r) => {
          running -= 1;
          ended(i, r);
        });
      };
      startNext();
      // HTTP may be asked but no source can be now: it joins once one can.
      if (!httpIn) replan();
    });
  }
}

/**
 * Which levels a session offers (NFX-10 §1, NFX-03 §§4–5), as plain data: no network, no
 * hls.js, no WASM. `open()` (./lib.ts) applies it; unit.ts tests it.
 *
 * What beacons say an origin serves (`OriginSource.renditions`) is a hint, never a
 * constraint (nfx #85): it orders which origin is tried first (`originOrder`) and which
 * renditions are asked for first (`probeOrder`). Which levels a session offers is what the
 * origin itself answers for (./probe.ts), cut by the caller's `renditions`.
 *
 * A level is matched to its rendition by its playlist's content name (NFX-10 §2), never by
 * bitrate or size: the last element of the playlist URL's path is `<sha256>.<ext>`, and the
 * hash list's `renditions[].playlist` names the playlist file with that sha256. This is
 * nfx-proto's `HashList::rendition_for_playlist`, the rule the mesh's swarm IDs follow.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */

/** Most ids `open()`'s `renditions` and an `OriginSource` take, and a beacon's seeder names. */
export const MAX_RENDITIONS = 32;
/** Longest rendition id counted from a beacon (a hash list's ids are labels like `720p`). */
export const MAX_RENDITION_ID_LENGTH = 64;
/** The rendition id reserved for the metadata collection (NFX-03 §4, NFX-06 §2). */
export const RESERVED_RENDITION_ID = 'meta';

/** A rendition id a beacon may name and this player counts: non-empty, not `meta`, at most 64 characters. */
export function beaconRenditionId(id: unknown): id is string {
  return typeof id === 'string' && id !== '' && id !== RESERVED_RENDITION_ID && id.length <= MAX_RENDITION_ID_LENGTH;
}

/** `id` for an error message: quoted, and cut short (ids come from callers and creators). */
function show(id: unknown): string {
  return JSON.stringify(typeof id === 'string' && id.length > 64 ? `${id.slice(0, 64)}…` : id) ?? String(id);
}

/** One rendition of a verified hash list: its id, and the sha256 and size of its playlist. */
export interface HashListRendition {
  id: string;
  playlist: string;
  /** The playlist's listed size in bytes, or null if the list gives none that is usable. */
  playlistSize: number | null;
}

/** What `open()` reads from a verified hash list. */
export interface HashListLevels {
  /** Its renditions, in its order. */
  renditions: HashListRendition[];
  /** The sha256 of its master playlist. */
  master: string | null;
}

/**
 * The renditions and master playlist of a hash list that nfx-proto has verified, from its
 * canonical JSON (`VerifiedHashList.toJSON()`). Verification guarantees each rendition names
 * a distinct playlist file; anything else is left out rather than guessed at.
 */
export function hashListLevels(json: string): HashListLevels {
  const list = JSON.parse(json) as { files?: unknown; renditions?: unknown };
  const playlists = new Map<string, { sha256: string; size: number | null }>();
  let master: string | null = null;
  for (const f of Array.isArray(list.files) ? (list.files as unknown[]) : []) {
    const { name, role, sha256, size } = (f ?? {}) as { name?: unknown; role?: unknown; sha256?: unknown; size?: unknown };
    if (typeof name !== 'string' || typeof sha256 !== 'string') continue;
    const bytes = typeof size === 'number' && Number.isSafeInteger(size) && size >= 0 ? size : null;
    if (role === 'playlist' && !playlists.has(name)) playlists.set(name, { sha256, size: bytes });
    if (role === 'playlist-master' && master === null) master = sha256;
  }
  const renditions: HashListRendition[] = [];
  for (const r of Array.isArray(list.renditions) ? (list.renditions as unknown[]) : []) {
    const { id, playlist } = (r ?? {}) as { id?: unknown; playlist?: unknown };
    const file = typeof playlist === 'string' ? playlists.get(playlist) : undefined;
    if (typeof id === 'string' && file !== undefined) renditions.push({ id, playlist: file.sha256, playlistSize: file.size });
  }
  return { renditions, master };
}

/**
 * The sha256 that `url`'s last path element names as a content name (`<sha256>.<ext>`,
 * NFX-05 §3), or null: how a playlist URL maps to its rendition (NFX-10 §2).
 */
export function contentHash(url: string, base?: string): string | null {
  let path: string;
  try {
    path = new URL(url, base).pathname;
  } catch {
    return null;
  }
  const last = path.split('/').filter((p) => p !== '').pop() ?? '';
  const dot = last.indexOf('.');
  if (dot < 0 || dot === last.length - 1) return null;
  const hash = last.slice(0, dot);
  return /^[0-9a-f]{64}$/.test(hash) ? hash : null;
}

/**
 * `renditions` as `open()` takes it: null for every rendition, else 1 to `MAX_RENDITIONS`
 * distinct non-empty ids, never `meta`, in the caller's order. Throws a `TypeError` for
 * anything else, before anything is fetched.
 */
export function checkRenditions(list: unknown): string[] | null {
  if (list === undefined) return null;
  if (!Array.isArray(list)) throw new TypeError('nfx: renditions must be a list of rendition ids');
  if (list.length === 0) throw new TypeError('nfx: renditions must name at least one rendition (leave it out for every one)');
  if (list.length > MAX_RENDITIONS) throw new TypeError(`nfx: renditions names at most ${MAX_RENDITIONS} renditions`);
  const out: string[] = [];
  for (const id of list as unknown[]) {
    if (typeof id !== 'string' || id === '' || id === RESERVED_RENDITION_ID) {
      throw new TypeError(`nfx: renditions: ${show(id)} is not a rendition id`);
    }
    if (out.includes(id)) throw new TypeError(`nfx: renditions: ${show(id)} is named twice`);
    out.push(id);
  }
  return out;
}

/**
 * Whether an origin's hint (`hint`: what beacons say it serves; null: no claim, every
 * rendition) names any of `wanted` (null: every rendition of the hash list). A hint only:
 * `originOrder` tries an origin whose hint does not after those whose hint does, never
 * skips it.
 */
export function mayServe(wanted: readonly string[] | null, hint: readonly string[] | null): boolean {
  if (hint === null) return true;
  return wanted === null ? hint.length > 0 : wanted.some((id) => hint.includes(id));
}

/**
 * `origins` in the order `open()` tries them: those whose hint names an allowed rendition
 * (or makes no claim) first, then the rest, each group in the given order. Every origin is
 * kept: a beacon from any key can demote an origin this way, never remove it, and an
 * origin tried later is still asked what it holds.
 */
export function originOrder<T extends { renditions: readonly string[] | null }>(origins: readonly T[], wanted: readonly string[] | null): T[] {
  return [...origins.filter((o) => mayServe(wanted, o.renditions)), ...origins.filter((o) => !mayServe(wanted, o.renditions))];
}

/**
 * The renditions to ask an origin for, in order: those of `ids` (the allowed ones, in the
 * caller's order) that its hint names first, then the rest, at most `MAX_RENDITIONS`. A hint
 * orders, never removes; a rendition past the cap is not asked for, so it is not offered.
 */
export function probeOrder(ids: readonly string[], hint: readonly string[] | null): string[] {
  const named = hint === null ? [...ids] : ids.filter((id) => hint.includes(id));
  const rest = hint === null ? [] : ids.filter((id) => !hint.includes(id));
  return [...named, ...rest].slice(0, MAX_RENDITIONS);
}

/**
 * A session's renditions on one origin: the allowed ones (`wanted`, or every id of the hash
 * list in its order) that the origin answered for (`held`, from its probes; null before
 * they ran: every allowed one), in `wanted`'s order. Empty when it holds none of them.
 * Throws a `RangeError` for an id of `wanted` the hash list (`ids`) does not have: a
 * caller's mistake, the same on every origin, so `open()` checks it before any probe.
 */
export function sessionRenditions(
  ids: readonly string[],
  wanted: readonly string[] | null,
  held: readonly string[] | null,
): string[] {
  const missing = wanted?.find((id) => !ids.includes(id));
  if (missing !== undefined) {
    const has = ids.slice(0, 16).map(show).join(', ') + (ids.length > 16 ? ', …' : '');
    throw new RangeError(`nfx: renditions: ${show(missing)} is not a rendition of this video (it has ${has})`);
  }
  return (wanted ?? ids).filter((id) => held === null || held.includes(id));
}

/**
 * hls.js 1.7.3's master playlist pattern (`MASTER_PLAYLIST_REGEX` in its m3u8 parser), so a
 * cut removes exactly what hls.js would read as a variant: `#EXT-X-STREAM-INF` through the
 * next line that is neither empty nor a tag. Every other match is left as it is.
 */
const MASTER_PLAYLIST =
  /#EXT-X-STREAM-INF:([^\r\n]*)(?:[\r\n](?:#[^\r\n]*)?)*([^\r\n]+)|#EXT-X-(I-FRAME-STREAM-INF|SESSION-DATA|SESSION-KEY|DEFINE|CONTENT-STEERING|START):([^\r\n]*)(?:[\r\n]+|$)/g;

/** Each variant hls.js would read in `text`: where it is, and the playlist sha256 its URI names. */
function variants(text: string, base: string): { start: number; end: number; hash: string | null }[] {
  const re = new RegExp(MASTER_PLAYLIST.source, 'g');
  const out: { start: number; end: number; hash: string | null }[] = [];
  for (let m = re.exec(text); m !== null; m = re.exec(text)) {
    if (m[2] !== undefined) out.push({ start: m.index, end: m.index + m[0].length, hash: contentHash(m[2], base) });
  }
  return out;
}

/**
 * `text`, a verified master playlist fetched from `base`, with every variant whose playlist
 * is not one of `keep` (sha256s) cut out, and how many variants are left. Throws if what is
 * left still names another playlist when read again (fail closed; it cannot happen with the
 * pattern above, and is checked rather than assumed).
 */
export function cutMaster(text: string, base: string, keep: ReadonlySet<string>): { text: string; kept: number } {
  let out = '';
  let at = 0;
  for (const v of variants(text, base)) {
    if (v.hash !== null && keep.has(v.hash)) continue;
    out += text.slice(at, v.start);
    at = v.end;
  }
  out += text.slice(at);
  const left = variants(out, base);
  if (left.some((v) => v.hash === null || !keep.has(v.hash))) throw new Error('nfx: the master playlist could not be cut to the allowed renditions');
  return { text: out, kept: left.length };
}

/** How long playback of a page that asks peers only stands still on one segment before it gives up on the rendition (after the restore: with no byte of it). */
export const SET_ASIDE_AFTER_MS = 15_000;

/**
 * The renditions a session set aside (NFX-10 §6.10 "Which levels"). A peer's `have` is a claim:
 * a page that takes segments from peers only, its playback standing still for `SET_ASIDE_AFTER_MS`
 * on one segment, whatever bytes of it or of later segments come (a peer too slow to keep playback
 * going is no better than none), gives up on the rendition it waits for and picks its levels again
 * without it. Each is set aside once; when no other verifies, all are offered again and none is
 * set aside after that: each further wait, with no byte of the segment from a peer (bytes of
 * segments fetched ahead do not count), moves playback to the offered rendition waited for least
 * recently (`next`). A move restarts the segment from its first byte, so a segment still coming
 * after the restore is waited for: the restarts stay bounded.
 */
export class SetAside {
  readonly #ids = new Set<string>();
  #segment: string | null = null;
  #bytes = -1;
  #since: number | null = null;
  #restored = false;
  /** Since the restore: when playback last waited for each rendition. */
  readonly #waited = new Map<string, number>();

  /**
   * Whether the play has waited long enough: `starved` now, for `segment` (what playback needs
   * next), of which peers have sent `bytes` so far. Another segment, or playback going on, starts
   * the wait again. Before the restore bytes of this one do not, so a peer that sends it too
   * slowly cannot keep the rendition offered; after it they do, so a move never restarts a
   * segment still coming.
   */
  stuck(starved: boolean, segment: string, bytes: number, now: number): boolean {
    const more = this.#restored && bytes !== this.#bytes;
    if (!starved || segment !== this.#segment || more || this.#since === null) {
      this.#segment = segment;
      this.#bytes = bytes;
      this.#since = starved ? now : null;
      return false;
    }
    return now - this.#since >= SET_ASIDE_AFTER_MS;
  }

  /** Set `id` aside; false if it was, or once all were taken back. The wait starts again. */
  add(id: string): boolean {
    this.#since = null;
    if (this.#restored || this.#ids.has(id)) return false;
    this.#ids.add(id);
    return true;
  }

  /** Playback went on before the levels changed: `id` counts again. */
  undo(id: string): void {
    this.#ids.delete(id);
  }

  /** No other rendition verifies: offer them all again, and set none aside from now on. */
  takeBack(): void {
    this.#ids.clear();
    this.#restored = true;
  }

  /** Whether all were taken back: a wait then moves playback (`next`) instead of setting one aside. */
  get restored(): boolean {
    return this.#restored;
  }

  /**
   * After the restore: playback waited for `id` until `now`, and `offered` are the renditions
   * offered now. The one to move playback to is the one waited for least recently: first one
   * not waited for since the restore, in `offered`'s order. The wait starts again.
   */
  next(id: string, offered: readonly string[], now: number): string | undefined {
    this.#since = null;
    this.#waited.set(id, now);
    let best: string | undefined;
    let at = Infinity;
    for (const o of offered) {
      const t = this.#waited.get(o) ?? -Infinity;
      if (t < at) {
        best = o;
        at = t;
      }
    }
    return best;
  }

  /** `ids` without those set aside. */
  left(ids: readonly string[]): string[] {
    return ids.filter((id) => !this.#ids.has(id));
  }
}

/** A play's wait as one sample saw it, for `sameWait`. */
export interface WaitMark {
  /** When playback began standing still, or null while it plays. */
  readonly since: number | null;
  /** How many times the session's source has changed (`setSegmentSource`) so far. */
  readonly changes: number;
  /** Whether the session's source is `peers-only` now. */
  readonly peersOnly: boolean;
  /** The segment playback needs next. */
  readonly segment: string;
  /** The bytes of `segment` peers have sent so far. */
  readonly bytes: number;
}

/**
 * Whether the wait that asked for a re-pick (`then`) is still the one now, so the re-pick may be
 * acted on (NFX-10 §6.10 "Which levels"): the same stall, never interrupted by playing on or by
 * a source other than `peers-only` (a change of source counts, even one changed back: every
 * moment outside `peers-only` starts the wait again), on the same segment, and after the restore
 * with no byte of it since (a move would restart it).
 */
export function sameWait(then: WaitMark, now: WaitMark, restored: boolean): boolean {
  return (
    now.since !== null &&
    now.since === then.since &&
    now.changes === then.changes &&
    now.peersOnly &&
    now.segment === then.segment &&
    (!restored || now.bytes === then.bytes)
  );
}

/**
 * The renditions to offer of those whose playlist and init verified from peers (`verified`, in
 * the session's order), by what connected peers' `have`s claim once the probes are done (NFX-10
 * §6.10 "Which levels"): those named in `whole`, or those named in `part` when none is; after the
 * restore (`every`), each named either way. A rendition no `have` names now is not offered,
 * though it verified: the `have` that named it was withdrawn meanwhile (a `missing` for its
 * playlist or init) or its peer has gone. `inPart` says the offer is of `part` ones alone.
 */
export function peerChoice(
  verified: readonly string[],
  claims: { readonly whole: readonly string[]; readonly part: readonly string[] },
  every: boolean,
): { chosen: string[]; inPart: boolean } {
  const whole = verified.filter((id) => claims.whole.includes(id));
  const part = verified.filter((id) => claims.part.includes(id));
  if (every) return { chosen: verified.filter((id) => whole.includes(id) || part.includes(id)), inPart: false };
  return whole.length > 0 ? { chosen: whole, inPart: false } : { chosen: part, inPart: part.length > 0 };
}

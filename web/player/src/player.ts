/**
 * The NFX test player: a thin page over the library (./lib.ts), so its e2e suites test the
 * library's code. Two ways in:
 *
 * - `?a=<manifest address>&relay=<ws(s) URL>[&relay=…][&origin=<hint>]`: resolve the
 *   current signed manifest over Nostr, then play from an origin named by a verified
 *   beacon's `https` endpoint (or the hint). The trackers seeders' beacons name in
 *   `webrtc` endpoints are used too, and the STUN servers the video's creator names (the
 *   `stun` endpoint of its own beacon, NFX-10 §1), picked by `selectStun` after any
 *   `&stun=`: global unicast, port 1024 or above, at most 4. Signatures give the anchor;
 *   endpoints are only hints.
 * - `?origin=<url>&root=<hex>[&video=<d>&segs=<n>]`: play a known root from a known origin.
 *
 * A loader wrapper checks every playlist, init and segment with nfx-proto (WASM) before
 * hls.js sees a byte: a mismatch is a load error, never data.
 *
 * With `&tracker=<wss URL>` (repeatable), or trackers from beacons, the player also joins
 * the NFX-10 browser mesh: segments may then come from other viewers, checked by the same
 * verifier. With `&signal=nostr`, the mesh signals over Nostr instead (NFX-10 §6): through
 * the page's `&relay=` URLs (up to 8), with no tracker at all, and beacon-named trackers
 * are not used. `&stun=<stun: URL>` adds an ICE server; the page has none of its own by
 * default, so only the STUN servers the creator chose learn who watches (and, with
 * `&signal=nostr`, a seeder's at the address of a peer it already signals with, when no
 * server it asks gives a mapping). With `&signal=nostr`, it also asks the STUN server each
 * of its relays names for itself in its NIP-11 document (`nfx.stun_port`, NFX-10 §1), after
 * its own and before the creator's: the relay sees the viewer's address anyway. `&relayStun=0`
 * turns that off, for a viewer behind a proxy, a VPN or Tor. Test knobs, which change where
 * bytes come from and never whether they are checked: `&httpWindow=<s>` (seconds ahead
 * fetched over HTTP), `&level=<n>` (pin a level), and `&segmentSource=<peers-then-https|
 * peers-only|https-first>` with `&peerWaitMs=<ms>` (where the mesh takes segments from).
 *
 * Keeping (NFX-18, NFX-10 §7) is off unless the URL says `&keep=1` on a loopback host: the page then opens the
 * keep store (`&keepCap=<bytes>`) and keeps what it plays past the minimum
 * (`&keepMinimum=<s>`, default 60), and replays it from there first. Test hooks:
 * `__nfxKeep` (the store's `idle`, `list` and `usage`) and `__nfxDestroy()`.
 *
 * Which renditions it offers (NFX-03 §5, NFX-10 §1): by address, each beacon-named origin
 * goes to the library with the renditions its `https` endpoint names, as a hint, and the
 * library offers what the origin it plays from answers that it holds (nfx #85). The page
 * never turns what beacons say (`availability`, `originSources`) into a list of allowed
 * renditions: beacons come from any key, and such a list would let one cut the levels.
 * `&renditions=<id>[,<id>…]` (test knob) passes a list, as given.
 *
 * "Stats for nerds" (./nerd.ts, nfx #99) shows where the bytes come from: right-click the
 * video, the button, or `n`. Peers' addresses only behind its "Show addresses" switch.
 *
 * `window.__nfx` exposes state for automation.
 */
import {
  type Endpoints,
  type Level,
  MAX_ICE_SERVERS,
  MAX_RELAYS,
  MAX_TRACKERS,
  type KeepOptions,
  type KeepStats,
  type KeepStore,
  type MeshStats,
  type SegmentSource,
  type OpenCommon,
  type OriginSource,
  type PlayerEvent,
  type RenditionAvailability,
  type Session,
  type Signaling,
  type StunFallback,
  init,
  open,
  openKeepStore,
  relayUrl,
  resolveManifest,
  selectStun,
  trackerUrl,
  watchEndpoints,
} from './lib';
import { type NerdPanel, nerdPanel } from './nerd';

/** How long to wait for a seeder's beacon to name an origin (beacons republish at TTL/2). */
const ORIGIN_WAIT_MS = 90_000;

interface State {
  secureContext: boolean;
  resolved: { a: string; title: string; root: string; video: string; segs: number; created_at: number } | null;
  origins: string[];
  /** Trackers named by seeders' beacons (all heard, before the cap). */
  beaconTrackers: string[];
  /** STUN servers the video's creator names (its own beacon's `stun` endpoint). */
  beaconStun: string[];
  /** Who holds which renditions, by the beacons heard last. */
  availability: RenditionAvailability | null;
  /** The beacon-named origins with the renditions each serves, as heard last. */
  originSources: OriginSource[];
  /** The `renditions` the session was opened with (null: every one). */
  renditions: string[] | null;
  origin: string | null;
  root: string | null;
  engine: string | null;
  verified: string[];
  rejected: { sha256: string | null; url: string; why: string }[];
  levels: { id: string; height: number; bitrate: number }[];
  playing: boolean;
  errors: string[];
  /** Peers first: the `waiting` and `resumed` events in order, the segments rescued over HTTPS, and why the mesh is blocked (or null). */
  waits: string[];
  rescues: string[];
  blocked: string | null;
  /** Keeping: the `keep` events in order (`state` or `state:why`), and the session's stats. */
  keepEvents: string[];
  readonly keep: KeepStats | null;
  readonly mesh: MeshStats | null;
  /** The stats panel (nfx #99). */
  readonly nerd: NerdPanel;
}

let session: Session | null = null;
/** Tells the beacon watch which origins delivered (NFX-17 §4.2), while one runs. */
let delivered: ((origin: string) => void) | null = null;
const st: State = {
  secureContext: window.isSecureContext,
  resolved: null,
  origins: [],
  beaconTrackers: [],
  beaconStun: [],
  availability: null,
  originSources: [],
  renditions: null,
  origin: null,
  root: null,
  engine: null,
  verified: [],
  rejected: [],
  levels: [],
  playing: false,
  errors: [],
  waits: [],
  rescues: [],
  blocked: null,
  keepEvents: [],
  get keep(): KeepStats | null {
    return session?.stats().keep ?? null;
  },
  get mesh(): MeshStats | null {
    return session?.stats().mesh ?? null;
  },
  get nerd(): NerdPanel {
    return nerd;
  },
};
(window as unknown as { __nfx: State }).__nfx = st;
/** For automation: change where the playing session takes its segments from. */
(window as unknown as { __nfxSegmentSource: (source: SegmentSource) => void }).__nfxSegmentSource = (source) => session?.setSegmentSource(source);
/** For automation: end the session (what it kept stays kept). */
(window as unknown as { __nfxDestroy: () => void }).__nfxDestroy = () => {
  session?.destroy();
  session = null;
};
/** The keep store, with `&keep=1`. */
let keepStore: KeepStore | null = null;
(window as unknown as { __nfxKeep: unknown }).__nfxKeep = {
  idle: () => keepStore?.idle(),
  list: () => keepStore?.list() ?? [],
  usage: () => keepStore?.usage() ?? 0,
};

const $ = <T extends HTMLElement>(id: string): T => document.getElementById(id) as T;
const nerd = nerdPanel({
  stage: $<HTMLDivElement>('stage'),
  video: $<HTMLVideoElement>('v'),
  button: $<HTMLButtonElement>('nerd-toggle'),
  stats: () => session?.stats() ?? null,
  addresses: () => session?.addresses() ?? Promise.resolve([]),
  title: () => st.resolved?.title ?? null,
});
const logEl = $<HTMLPreElement>('log');
/** The last lines logged; what relays and peers make the page log is theirs to choose, so it is capped. */
const LOG_LINES = 400;
const logLines: string[] = [];
const log = (m: string): void => {
  logLines.push(`${new Date().toISOString().slice(11, 19)} ${m.slice(0, 500)}`);
  if (logLines.length > LOG_LINES) logLines.splice(0, logLines.length - LOG_LINES);
  logEl.textContent = `${logLines.join('\n')}\n`;
};

const onEvent = (e: PlayerEvent): void => {
  switch (e.type) {
    case 'log':
      log(e.message);
      break;
    case 'origin':
      if (!e.ok) log(`origin ${e.origin} did not serve a verifying copy: ${e.why ?? ''}`);
      else delivered?.(e.origin);
      break;
    case 'verified':
      st.verified.push(e.sha256);
      break;
    case 'rejected':
      st.rejected.push({ sha256: e.sha256, url: e.url, why: e.why });
      break;
    case 'levels':
      st.levels = e.levels.map((l: Level) => ({ id: l.id, height: l.height, bitrate: l.bitrate }));
      break;
    case 'playing':
      st.playing = true;
      break;
    case 'waiting':
      if (st.waits.length < 1000) st.waits.push(`waiting:${e.reason}`);
      break;
    case 'resumed':
      if (st.waits.length < 1000) st.waits.push('resumed');
      break;
    case 'rescue':
      if (st.rescues.length < 1000) st.rescues.push(e.url);
      break;
    case 'mesh':
      st.blocked = e.why;
      break;
    case 'keep':
      if (st.keepEvents.length < 100) st.keepEvents.push(e.why ? `${e.state}:${e.why}` : e.state);
      break;
    case 'error':
      st.errors.push(e.message);
      break;
  }
};

const params = new URLSearchParams(location.search);
const a = params.get('a') ?? '';
const relays = params.getAll('relay').filter((r) => /^wss?:\/\//.test(r));
const origin = (params.get('origin') ?? '').replace(/\/+$/, '');
/** Every `origin` given: by origin and root, the session fetches from all of them (NFX-17 §4.3). */
const urlOrigins = params.getAll('origin').map((o) => o.replace(/\/+$/, '')).filter((o) => o !== '');
const root = params.get('root') ?? '';
const video = params.get('video');
const segs = Number(params.get('segs'));
const urlTrackers = [
  ...new Set(params.getAll('tracker').map(trackerUrl).filter((t): t is string => t !== null)),
].slice(0, MAX_TRACKERS);
const ownStun: string[] = params
  .getAll('stun')
  .filter((u) => /^stuns?:(?:[A-Za-z0-9.-]+|\[[0-9A-Fa-f:.]+\])(:\d{1,5})?$/.test(u))
  .slice(0, 2);
const iceServers: RTCIceServer[] = ownStun.map((urls) => ({ urls }));
/** `&signal=nostr`: the mesh signals through the page's relays, and no tracker. */
const nostrRelays =
  params.get('signal') === 'nostr'
    ? [...new Set(relays.map(relayUrl).filter((r): r is string => r !== null))].slice(0, MAX_RELAYS)
    : [];
/** `&relayStun=0`: ask no relay's STUN server (a viewer who hides its address from relays). */
const relayStun = params.get('relayStun') !== '0';
/** The mesh over Nostr, or through these trackers, or no mesh. */
const trackerSignaling = (urls: string[], stunFallback?: StunFallback): Signaling | undefined =>
  nostrRelays.length > 0
    ? {
        kind: 'nostr',
        relays: nostrRelays,
        ...(stunFallback ? { stunFallback } : {}),
        ...(relayStun ? { relayStun: { own: ownStun } } : {}),
      }
    : urls.length > 0
      ? { kind: 'trackers', urls }
      : undefined;
/**
 * `&noorigin=1` (with `a` and `&signal=nostr`): play from peers alone, from the manifest
 * (NFX-10 §§6.9-6.10): `open()` gets no origin, so nothing is asked of any.
 */
const noOrigin = params.get('noorigin') === '1';
/** `&renditions=`: passed to the library as given, so it refuses a bad list itself. */
const urlRenditions = params.has('renditions') ? (params.get('renditions') ?? '').split(',') : undefined;
const whole = (v: string | null, max: number): number | undefined => {
  const n = Number(v);
  return v !== null && Number.isSafeInteger(n) && n >= 0 && n <= max ? n : undefined;
};
/**
 * `&keep=1`: keep what plays (`&keepMinimum=<s>`, `&keepCap=<bytes>`), passed as given so the library refuses a bad value.
 * Honoured on a loopback host only: this page shows no NFX-18 §6 notice, so a link must not turn keeping on elsewhere.
 */
const keepWanted =
  params.get('keep') === '1' && ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname);
const keepMinimum = params.has('keepMinimum') ? Number(params.get('keepMinimum')) : undefined;
const keepCap = params.has('keepCap') ? Number(params.get('keepCap')) : undefined;
/** Open the keep store when the URL asks for it; a browser that refuses plays without keeping. */
async function openKeep(): Promise<void> {
  if (!keepWanted || keepStore !== null) return;
  try {
    keepStore = await openKeepStore(keepCap === undefined ? {} : { capBytes: keepCap });
  } catch (e) {
    log(`keep store: ${e instanceof Error ? e.message : String(e)}; playing without keeping`);
  }
}
const keepOption = (): { keep?: KeepOptions } =>
  keepStore === null ? {} : { keep: { store: keepStore, ...(keepMinimum === undefined ? {} : { minimumSeconds: keepMinimum }) } };
const common = {
  iceServers,
  onEvent,
  httpWindow: whole(params.get('httpWindow'), 600),
  level: whole(params.get('level'), 16),
  // Passed as given, so the library refuses a bad value itself.
  ...(params.has('segmentSource') ? { segmentSource: params.get('segmentSource') as SegmentSource } : {}),
  ...(params.has('peerWaitMs') ? { peerWaitMs: Number(params.get('peerWaitMs')) } : {}),
} satisfies Partial<OpenCommon>;

/** Open a session, and show it in `__nfx`. */
async function play(opts: Parameters<typeof open>[1]): Promise<void> {
  await openKeep();
  const s = await open($<HTMLVideoElement>('v'), { ...opts, ...keepOption() });
  session = s;
  st.renditions = opts.renditions ? [...opts.renditions] : null;
  const stats = s.stats();
  st.origin = stats.origin;
  st.root = stats.root;
  st.engine = stats.engine;
}

/** Resolve `a` over `relays`, then play from the first origin that serves a verifying copy. */
async function startByAddress(a: string, relays: string[], hint: string | null): Promise<void> {
  const m = await resolveManifest(a, relays);
  st.resolved = { a: m.a, title: m.title, root: m.root, video: m.video, segs: m.segs, created_at: m.created_at };
  log(`manifest "${m.title}" (${m.video}), revision ${m.created_at}, root ${m.root.slice(0, 12)}…`);
  if (noOrigin) {
    // Nothing but the manifest: the video room finds the peers, and every file is theirs. The
    // video room is a Nostr room: without Nostr signaling there is nowhere to meet them.
    if (nostrRelays.length === 0) throw new Error('noorigin=1 needs &signal=nostr and at least one valid ws:// or wss:// relay: peers are met in the video room, over Nostr');
    await play({ ...common, manifestJson: m.event, origins: [], renditions: urlRenditions, signaling: trackerSignaling([]) });
    return;
  }
  let heard: Endpoints = {
    origins: [],
    originSources: [],
    trackers: [],
    stunServers: [],
    stunCreator: [],
    stunSeeders: [],
    seeders: 0,
    availability: { seeders: 0, all: 0, renditions: [] },
  };
  let wake: (() => void) | null = null;
  // Seeder lookup (NFX-17): off unless the URL says `ask=1`. An ask is a public signal that a
  // video is starting, and this test page starts playing on load without a Play press, so it
  // asks only when told to. A product viewer asks when its user presses Play.
  const ask = params.get('ask') === '1';
  const stop = watchEndpoints(
    a,
    m.namespace,
    relays,
    (e) => {
    heard = e;
    // Every source heard of while playing joins the session (NFX-17 §4.3).
    session?.addSources(e.originSources);
    st.availability = e.availability;
    st.originSources = e.originSources;
    for (const o of e.origins) {
      if (!st.origins.includes(o)) {
        st.origins.push(o);
        log(`a seeder names origin ${o}`);
      }
    }
    for (const t of e.trackers) {
      if (!st.beaconTrackers.includes(t)) {
        st.beaconTrackers.push(t);
        log(`a seeder names tracker ${t}`);
      }
    }
    for (const url of e.stunCreator) {
      if (!st.beaconStun.includes(url)) {
        st.beaconStun.push(url);
        log(`the creator names STUN server ${url}`);
      }
    }
    wake?.();
    },
    { ask },
  );
  delivered = stop.delivered;
  stop.ask();
  const tried = new Set<string>();
  let pending = hint ? [hint] : [];
  // Once playing, the watch stays for the page's life: the fallback reads fresh beacons
  // (they live 60 to 120 s) for every later connection.
  let playing = false;
  try {
    const deadline = Date.now() + ORIGIN_WAIT_MS;
    for (;;) {
      const fresh = [...new Set([...pending, ...heard.origins])].filter((o) => !tried.has(o));
      pending = [];
      if (fresh.length > 0) {
        fresh.forEach((o) => tried.add(o));
        // The page's own trackers first, then what seeders named by now.
        const trackers = [...new Set([...urlTrackers, ...heard.trackers])].slice(0, MAX_TRACKERS);
        // Likewise its own STUN servers, then those the creator names, by NFX-10 §1's rules.
        // Its relays' come between the two, in the library, as their documents arrive.
        const stun = selectStun(ownStun, [], heard.stunCreator)
          .slice(0, MAX_ICE_SERVERS)
          .map((urls) => ({ urls }));
        // Each beacon-named origin with the renditions beacons claim it serves (a hint the
        // library only orders by); the page's own hint makes no claim.
        // The page's own hint stays its own (tier 4), whatever a beacon says of it.
        const origins = fresh.map((o): string | OriginSource => (o === hint ? o : (heard.originSources.find((s) => s.url === o) ?? o)));
        // If no server it asks finds a mapping (or it asks none): a seeder's server at a
        // peer's own address.
        const stunFallback: StunFallback = { own: ownStun, seeders: () => heard.stunSeeders };
        try {
          await play({ ...common, iceServers: stun, manifestJson: m.event, origins, renditions: urlRenditions, signaling: trackerSignaling(trackers, stunFallback) });
          // Sources heard of while `open()` was pending had no session to join: add them now.
          if (heard.originSources.length > 0) session?.addSources(heard.originSources);
          playing = true;
          return;
        } catch (e) {
          log(e instanceof Error ? e.message : String(e));
          // A refusal of the page's own options holds for every origin: give up. So does any
          // failure under peers-only with the file channel (Nostr signaling, NFX-10 §7.3), which
          // asks no origin for anything: another one changes nothing. Without the file channel a
          // session takes its start-up files over HTTPS whatever its source, so the next origin
          // a beacon names may still serve them.
          const fileChannel = nostrRelays.length > 0;
          if (e instanceof RangeError || e instanceof TypeError || (common.segmentSource === 'peers-only' && fileChannel)) throw e;
          continue;
        }
      }
      const left = deadline - Date.now();
      if (left <= 0) throw new Error('no origin served a verifying copy in time');
      if (heard.origins.length === 0) log('waiting for a seeder beacon that names an https origin…');
      await new Promise<void>((r) => {
        wake = r;
        setTimeout(r, Math.min(left, 5_000));
      });
      wake = null;
    }
  } finally {
    if (!playing) {
      stop();
      delivered = null;
    }
  }
}

const fail = (e: Error): void => {
  st.errors.push(e.message);
  log(`error: ${e.message}`);
};

$<HTMLInputElement>('a').value = a;
$<HTMLInputElement>('relay').value = relays[0] ?? '';
$<HTMLInputElement>('origin').value = origin;
$<HTMLInputElement>('root').value = root;
if (a) {
  if (relays.length === 0) fail(new Error('an address needs at least one ws:// or wss:// relay'));
  else init().then(() => startByAddress(a, relays, origin || null)).catch(fail);
} else if (origin && root) {
  const bound = video && Number.isSafeInteger(segs) && segs > 0 ? { video, segs } : {};
  init()
    .then(() => play({ ...common, renditions: urlRenditions, root, ...bound, origins: urlOrigins, signaling: trackerSignaling(urlTrackers) }))
    .catch(fail);
}

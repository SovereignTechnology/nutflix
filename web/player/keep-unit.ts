/**
 * Unit checks for keeping (./src/keep/, NFX-18, NFX-10 §7) and the provider tiers of
 * ./src/session-sources.ts (decision record 0112 point 8), in Node: the store over an
 * in-memory backend with IndexedDB's all-or-nothing transactions, sha256 from node:crypto, a
 * hand-driven clock for deadlines, and a fake media element for the play clock. The same store
 * over real IndexedDB is e2e-keep.ts's.
 *
 * - store: a file's bytes and entry in one transaction (a failure between them leaves
 *   neither), keys `<root>/<sha256>`, eviction of watched-only videos least recently played
 *   first, never one playing or downloaded, `full` at the cap, a read that fails its sha256
 *   dropped and never returned, a rendition recorded held in the commit that completes it;
 * - session: nothing written before the minimum of seconds played (seeks count nothing), then
 *   everything held in RAM; the engine storage's usage is RAM only; a tampered stored file is
 *   refused and fetched again; the end of a session deletes nothing;
 * - tiers: the keep store, then the next provider, then HTTP; null hands on at once, a
 *   deadline starts the next tier too, the last tier with a chance waits; a provider that
 *   throws or sends bytes that do not verify counts as null; one may decline a role; an empty
 *   HTTP set ends nothing at once.
 *
 * Usage: npm run unit:keep
 */
import { createHash } from 'node:crypto';

import type { CommonCoreConfig, StreamConfig } from 'p2p-media-loader-core';

import { ALL_FAILED_WAIT_MS } from './src/fetcher';
import { canTellTabs, claimRoots, holdPlaying } from './src/keep/idb';
import { KeepSession, PENDING_MAX_BYTES, type PlayClockElement, playlistLayout } from './src/keep/session-store';
import { type KeepBackend, type KeepTx, Keeper, STORES, type StoreName } from './src/keep/store';
import { type FileProvider, type FileWant, SessionSources, type SourcesEnv } from './src/session-sources';
import { REST_MS } from './src/sources';

let bad = 0;
let ran = 0;
function eq(what: string, got: unknown, want: unknown): void {
  ran += 1;
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    bad += 1;
    console.error(`${what}: got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
  }
}

const sha = (b: Uint8Array | string): string => createHash('sha256').update(typeof b === 'string' ? Buffer.from(b) : b).digest('hex');
const enc = (s: string): Uint8Array => new TextEncoder().encode(s);
/** Bytes made at run time, never fixed key material. */
const blob = (label: string, size: number): Uint8Array => {
  const out = new Uint8Array(size);
  const seed = createHash('sha256').update(label).digest();
  for (let i = 0; i < size; i++) out[i] = seed[i % seed.length]! ^ (i & 0xff);
  return out;
};

const flush = async (): Promise<void> => {
  for (let i = 0; i < 30; i++) await new Promise((r) => setImmediate(r));
};

/**
 * IndexedDB's semantics, in memory: a transaction's writes land together when it ends, or not
 * at all, and transactions run one after another (IndexedDB's overlapping ones do).
 */
class MemBackend implements KeepBackend {
  readonly data = new Map<StoreName, Map<string, unknown>>(STORES.map((s) => [s, new Map()]));
  /** Fail the put that matches (an injected error, as a quota error would be). */
  failPut: ((store: StoreName, key: string) => boolean) | null = null;
  /** Holds every transaction back until it settles (a slow disk). */
  hold: Promise<void> | null = null;
  transactions = 0;
  /** How often every value of a store was read. */
  scans = 0;
  #tail: Promise<unknown> = Promise.resolve();

  run<T>(stores: readonly StoreName[], mode: 'readonly' | 'readwrite', fn: (tx: KeepTx) => Promise<T>): Promise<T> {
    const r = this.#tail.then(() => this.#one(stores, mode, fn));
    this.#tail = r.catch(() => {});
    return r;
  }

  async #one<T>(stores: readonly StoreName[], mode: 'readonly' | 'readwrite', fn: (tx: KeepTx) => Promise<T>): Promise<T> {
    this.transactions += 1;
    if (this.hold !== null) await this.hold;
    const work = new Map(stores.map((s) => [s, new Map(this.data.get(s))]));
    const of = (s: StoreName): Map<string, unknown> => {
      const m = work.get(s);
      if (!m) throw new Error(`store ${s} is not in this transaction`);
      return m;
    };
    const write = (s: StoreName): Map<string, unknown> => {
      if (mode === 'readonly') throw new Error('readonly transaction');
      return of(s);
    };
    const tx: KeepTx = {
      get: async (s, k) => structuredClone(of(s).get(k)),
      put: async (s, k, v) => {
        if (this.failPut?.(s, k)) throw new Error('injected failure');
        write(s).set(k, structuredClone(v));
      },
      delete: async (s, k) => {
        write(s).delete(k);
      },
      keys: async (s, lo, hi) => [...of(s).keys()].filter((k) => k >= lo && k <= hi).sort(),
      values: async (s) => {
        this.scans += 1;
        return [...of(s).values()].map((v) => structuredClone(v));
      },
    };
    const r = await fn(tx);
    if (mode === 'readwrite') for (const [s, m] of work) this.data.set(s, m);
    return r;
  }

  close(): void {}

  count(s: StoreName): number {
    return this.data.get(s)!.size;
  }
}

class Clock {
  t = 0;
  #timers: { at: number; run: () => void }[] = [];
  now = (): number => this.t;
  sleep = (ms: number): Promise<void> => new Promise((r) => this.#timers.push({ at: this.t + ms, run: r }));
  async advance(ms: number): Promise<void> {
    const end = this.t + ms;
    // What is already due at this instant settles before time moves on.
    await flush();
    while (this.t < end) {
      this.t = Math.min(end, this.t + 50);
      const due = this.#timers.filter((x) => x.at <= this.t);
      this.#timers = this.#timers.filter((x) => x.at > this.t);
      for (const x of due) x.run();
      await flush();
    }
  }
}

/** A media element as far as the play clock reads it. */
class FakeVideo extends EventTarget implements PlayClockElement {
  currentTime = 0;
  seeking = false;
  playbackRate = 1;
  addEventListener(type: string, fn: () => void): void {
    super.addEventListener(type, fn);
  }
  removeEventListener(type: string, fn: () => void): void {
    super.removeEventListener(type, fn);
  }
  /** Play `seconds` in steps of 0.25 s, a `timeupdate` each. */
  play(seconds: number): void {
    for (let s = 0; s < seconds; s += 0.25) {
      this.currentTime += 0.25;
      this.dispatchEvent(new Event('timeupdate'));
    }
  }
  seek(to: number): void {
    this.seeking = true;
    this.dispatchEvent(new Event('seeking'));
    this.currentTime = to;
    this.dispatchEvent(new Event('timeupdate'));
    this.seeking = false;
    this.dispatchEvent(new Event('seeked'));
  }
}

/** A small video: a hash list (bytes only; its sha256 is the root), a master, one playlist, an init and four segments. */
function video(label: string) {
  const init = blob(`${label}:init`, 600);
  const segs = [0, 1, 2, 3].map((i) => blob(`${label}:seg${i}`, 4000 + i));
  const initSha = sha(init);
  const segShas = segs.map(sha);
  const playlist = enc(
    ['#EXTM3U', '#EXT-X-VERSION:7', '#EXT-X-TARGETDURATION:4', `#EXT-X-MAP:URI="${initSha}.mp4"`, ...segShas.flatMap((s) => ['#EXTINF:4.0,', `${s}.m4s`]), '#EXT-X-ENDLIST', ''].join('\n'),
  );
  const playlistSha = sha(playlist);
  const master = enc(`#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\n${playlistSha}.m3u8\n`);
  const masterSha = sha(master);
  const hashList = enc(JSON.stringify({ label, files: [masterSha, playlistSha, initSha, ...segShas] }));
  const root = sha(hashList);
  const files = [
    { sha256: masterSha, role: 'playlist-master', size: master.byteLength },
    { sha256: playlistSha, role: 'playlist', size: playlist.byteLength },
    { sha256: initSha, role: 'init', size: init.byteLength },
    ...segs.map((s, i) => ({ sha256: segShas[i]!, role: 'segment', size: s.byteLength })),
  ];
  const swarm = `nfx:test:${label}/360p`;
  const bySha = new Map<string, Uint8Array>([
    [root, hashList],
    [masterSha, master],
    [playlistSha, playlist],
    [initSha, init],
    ...segs.map((s, i): [string, Uint8Array] => [segShas[i]!, s]),
  ]);
  return { root, hashList, master, masterSha, playlist, playlistSha, init, initSha, segs, segShas, files, swarm, bySha, list: { video: `nfx:test:${label}`, files, renditions: [{ id: '360p', playlist: playlistSha, swarm }] } };
}

const want = (root: string, sha256: string, role: FileWant['role'], ext: string, rendition: string | null = null): FileWant => ({
  path: role === 'hashlist' ? root : `${root}/${sha256}.${ext}`,
  root,
  sha256,
  role,
  rendition,
  maxBytes: 1 << 20,
  size: null,
  lastChance: false,
});

const core = { segmentMemoryStorageLimit: 512 } as unknown as CommonCoreConfig;
const stream = { highDemandTimeWindow: 15, httpDownloadTimeWindow: 3000 } as unknown as StreamConfig;
const MiB = 1_048_576;

async function storeChecks(): Promise<void> {
  const now = { t: 1_000 };
  const be = new MemBackend();
  const keeper = new Keeper(be, 30_000, { sha256: sha, now: () => now.t });
  const v = video('a');
  const put = (root: string, b: Uint8Array, role: 'segment' | 'init' | 'hashlist' = 'segment', rendition: string | null = '360p') =>
    keeper.put({ root, video: 'nfx:test:a', sha256: sha(b), role, rendition, bytes: b, reason: 'watched' });

  // One transaction: a failure between the bytes and the entry leaves neither.
  be.failPut = (s) => s === 'files';
  let threw = false;
  try {
    await put(v.root, v.segs[0]!);
  } catch {
    threw = true;
  }
  be.failPut = null;
  eq('store: a failed commit throws', threw, true);
  eq('store: a failed commit leaves no bytes, entry, video or usage', [be.count('bytes'), be.count('files'), be.count('videos'), be.count('meta')], [0, 0, 0, 0]);
  const tx0 = be.transactions;
  eq('store: stored', (await put(v.root, v.segs[0]!)).kind, 'stored');
  eq('store: one write transaction per file', be.transactions - tx0, 1);
  eq('store: keyed <root>/<sha256>, bytes and entry alike', [[...be.data.get('bytes')!.keys()], [...be.data.get('files')!.keys()]], [[`${v.root}/${v.segShas[0]}`], [`${v.root}/${v.segShas[0]}`]]);
  eq('store: again is already', (await put(v.root, v.segs[0]!)).kind, 'already');
  eq('store: bytes that are not the file are refused', (await keeper.put({ root: v.root, video: 'x', sha256: v.segShas[1]!, role: 'segment', rendition: '360p', bytes: v.segs[0]!, reason: 'watched' })).kind, 'refused');
  // The same bytes under two roots are two files.
  const other = video('b');
  eq('store: same bytes, another root: stored', (await put(other.root, v.segs[0]!)).kind, 'stored');
  eq('store: two entries', be.count('files'), 2);
  eq('store: usage counts both', await keeper.usage(), 2 * v.segs[0]!.byteLength);
  await keeper.remove(other.root);
  eq('store: remove takes one root only', [...(await keeper.storedShas(v.root))], [v.segShas[0]]);
  eq('store: remove frees its bytes', await keeper.usage(), v.segs[0]!.byteLength);

  // A read checks the sha256 again; bytes that fail are dropped, never returned.
  eq('store: a read verifies', sha((await keeper.read(v.root, v.segShas[0]!)).bytes!), v.segShas[0]);
  const k = `${v.root}/${v.segShas[0]}`;
  const stored = new Uint8Array(be.data.get('bytes')!.get(k) as ArrayBuffer);
  stored[10] = stored[10]! ^ 1;
  be.data.get('bytes')!.set(k, stored.buffer);
  const tampered = await keeper.read(v.root, v.segShas[0]!);
  eq('store: a tampered file is refused', [tampered.bytes, tampered.refused], [null, true]);
  eq('store: and dropped, entry and bytes', [be.data.get('bytes')!.has(k), be.data.get('files')!.has(k)], [false, false]);
  eq('store: no file left: the record stays, holding nothing', [(await keeper.list()).map((x) => [x.root, x.files, x.bytes]), await keeper.usage()], [[[v.root, 0, 0]], 0]);
  await keeper.remove(v.root);
  eq('store: until it is removed', be.count('videos'), 0);

  // A read that finds no bytes, and the repair after it bytes that fail: refused all the same.
  await put(v.root, v.segs[1]!);
  const k1 = `${v.root}/${v.segShas[1]}`;
  be.data.get('bytes')!.delete(k1);
  const reading = keeper.read(v.root, v.segShas[1]!);
  const bent = v.segs[1]!.slice();
  bent[3] = bent[3]! ^ 1;
  void be.run(['bytes'], 'readwrite', (tx) => tx.put('bytes', k1, bent.buffer));
  const repaired = await reading;
  eq('store: bad bytes the repair finds are refused too', [repaired.bytes, repaired.refused, be.data.get('files')!.has(k1)], [null, true, false]);
  await keeper.remove(v.root);

  // Eviction at the cap: watched-only, least recently played first, never playing or downloaded.
  const fill = async (label: string, at: number, reason: 'watched' | 'downloaded' = 'watched'): Promise<string> => {
    const x = video(label);
    now.t = at;
    const b = blob(`${label}:fill`, 9_000);
    eq(`store: ${label} stored`, (await keeper.put({ root: x.root, video: label, sha256: sha(b), role: 'segment', rendition: '360p', bytes: b, reason })).kind, 'stored');
    return x.root;
  };
  const r1 = await fill('one', 2_000);
  const r2 = await fill('two', 3_000);
  const r3 = await fill('three', 4_000);
  // Played again: now the most recent.
  now.t = 5_000;
  await keeper.touch(r1);
  const roots = async (): Promise<string[]> => (await keeper.list()).map((x) => x.root);
  eq('store: list, most recently played first', await roots(), [r1, r3, r2]);
  const r4 = await fill('four', 6_000);
  eq('store: at the cap, the least recently played watched video goes', (await roots()).sort(), [r1, r3, r4].sort());
  const { release } = await keeper.protect(r3);
  const r5 = await fill('five', 7_000);
  eq('store: never one that plays: the next least recent goes', (await roots()).sort(), [r3, r4, r5].sort());
  release();
  // A downloaded video is never evicted; with nothing else left to evict, the store is full.
  const kd = new Keeper(new MemBackend(), 20_000, { sha256: sha, now: () => now.t });
  const d1 = video('d1');
  const b1 = blob('d1', 9_000);
  await kd.put({ root: d1.root, video: 'd1', sha256: sha(b1), role: 'segment', rendition: '360p', bytes: b1, reason: 'downloaded' });
  const w1 = video('w1');
  const b2 = blob('w1', 9_000);
  await kd.put({ root: w1.root, video: 'w1', sha256: sha(b2), role: 'segment', rendition: '360p', bytes: b2, reason: 'watched' });
  const { release: stop } = await kd.protect(w1.root);
  const b3 = blob('w2', 9_000);
  const w2 = video('w2');
  eq('store: nothing evictable (downloaded, playing): full', (await kd.put({ root: w2.root, video: 'w2', sha256: sha(b3), role: 'segment', rendition: '360p', bytes: b3, reason: 'watched' })).kind, 'full');
  stop();
  // A root another tab plays is not taken (its exclusive Web Lock is not granted), so it stays.
  const claimed: string[] = [];
  const kl = new Keeper(new MemBackend(), 20_000, {
    sha256: sha,
    now: () => now.t,
    claim: async (rs) => {
      claimed.push(...rs);
      return { held: new Set(rs.filter((r) => r !== w1.root)), release: () => {} };
    },
  });
  await kl.put({ root: w1.root, video: 'w1', sha256: sha(b2), role: 'segment', rendition: '360p', bytes: b2, reason: 'watched' });
  await kl.put({ root: d1.root, video: 'd1', sha256: sha(b1), role: 'segment', rendition: '360p', bytes: b1, reason: 'watched' });
  eq('store: a root another tab plays is not evicted', (await kl.put({ root: w2.root, video: 'w2', sha256: sha(b3), role: 'segment', rendition: '360p', bytes: b3, reason: 'watched' })).kind, 'stored');
  eq('store: the other one went', (await kl.list()).map((x) => x.root).sort(), [w1.root, w2.root].sort());
  eq('store: only what was needed was asked for', claimed.filter((r) => r === d1.root).length, 1);

  // Nothing goes for a file that would not fit even then: 16 kB cap, 4 kB watched, 10 kB downloaded, 8 kB more.
  const bf = new MemBackend();
  const kf = new Keeper(bf, 16_000, { sha256: sha, now: () => now.t });
  const fw = video('fw');
  const fd = video('fd');
  const fn = video('fn');
  const bw = blob('fw', 4_000);
  const bd = blob('fd', 10_000);
  const bn = blob('fn', 8_000);
  await kf.put({ root: fw.root, video: 'fw', sha256: sha(bw), role: 'segment', rendition: '360p', bytes: bw, reason: 'watched' });
  await kf.put({ root: fd.root, video: 'fd', sha256: sha(bd), role: 'segment', rendition: '360p', bytes: bd, reason: 'downloaded' });
  eq('store: too big even after every eviction: full', (await kf.put({ root: fn.root, video: 'fn', sha256: sha(bn), role: 'segment', rendition: '360p', bytes: bn, reason: 'watched' })).kind, 'full');
  eq('store: and nothing went for it', [(await kf.list()).map((x) => x.root).sort(), await kf.usage()], [[fw.root, fd.root].sort(), 14_000]);
  // A record that says it holds more than its files do: its eviction is undone, not committed.
  const rec = bf.data.get('videos')!.get(fw.root) as { bytes: number };
  bf.data.get('videos')!.set(fw.root, { ...rec, bytes: 100_000 });
  eq('store: a record that overstates its size: full', (await kf.put({ root: fn.root, video: 'fn', sha256: sha(bn), role: 'segment', rendition: '360p', bytes: bn, reason: 'watched' })).kind, 'full');
  eq('store: and its files are still there', [(await kf.storedShas(fw.root)).size, await kf.usage()], [1, 14_000]);

  // A removal ends keeping for the sessions that started before it, not for later ones, and
  // only once it has committed.
  const br = new MemBackend();
  const kr = new Keeper(br, 1 << 20, { sha256: sha, now: () => now.t });
  const rv = video('rv');
  const rb = blob('rv', 1_000);
  const putR = () => kr.put({ root: rv.root, video: 'rv', sha256: sha(rb), role: 'segment', rendition: '360p', bytes: rb, reason: 'watched' });
  await putR();
  const markA = kr.removalMark(rv.root);
  const { release: relA } = await kr.protect(rv.root);
  await kr.remove(rv.root);
  const markB = kr.removalMark(rv.root);
  const { release: relB } = await kr.protect(rv.root);
  eq('store: removed for a session that started before the removal', kr.removedSince(rv.root, markA), true);
  eq('store: not for one that started after it, while the first still plays', kr.removedSince(rv.root, markB), false);
  await putR();
  br.failPut = (st) => st === 'meta';
  let removeFailed = false;
  try {
    await kr.remove(rv.root);
  } catch {
    removeFailed = true;
  }
  br.failPut = null;
  eq('store: a removal that fails marks nothing and keeps the files', [removeFailed, kr.removedSince(rv.root, markB), (await kr.storedShas(rv.root)).size], [true, false, 1]);
  relA();
  relB();

  // idle() waits for the writes queued before it, not for later ones.
  let openA: (() => void) | undefined;
  let openB: (() => void) | undefined;
  const qa = kr.enqueue(() => new Promise<void>((r) => (openA = r)));
  let idled = false;
  const idling = kr.idle().then(() => (idled = true));
  const qb = kr.enqueue(() => new Promise<void>((r) => (openB = r)));
  await flush();
  openA?.();
  await flush();
  eq('store: idle is the queue as it was when called', idled, true);
  openB?.();
  await Promise.all([qa, qb, idling]);

  // An entry whose bytes are gone: a read is a miss, the entry goes, and the file is stored again.
  const k0 = `${rv.root}/${sha(rb)}`;
  br.data.get('bytes')!.delete(k0);
  const gone = await kr.read(rv.root, sha(rb));
  eq('store: an entry without its bytes reads as a miss', [gone.bytes, gone.refused], [null, false]);
  eq('store: and goes, entry and usage', [br.data.get('files')!.has(k0), await kr.usage()], [false, 0]);
  eq('store: so the file is stored again when it comes', (await putR()).kind, 'stored');
  // A write that comes while the entry is still there without its bytes puts them right in
  // place, and a repair read after it leaves the good copy alone.
  br.data.get('bytes')!.delete(k0);
  const usageBefore = await kr.usage();
  eq('store: bytes gone under a standing entry: a write puts them back', (await putR()).kind, 'stored');
  eq('store: in place: one entry, the same usage', [br.data.get('files')!.has(k0), br.data.get('bytes')!.has(k0), await kr.usage()], [true, true, usageBefore]);
  eq('store: and a read after it gets the bytes', sha((await kr.read(rv.root, sha(rb))).bytes!), sha(rb));

  // close() takes nothing new, and what is queued still commits.
  let unblock: (() => void) | undefined;
  const blocker = kr.enqueue(() => new Promise<void>((r) => (unblock = r)));
  const cv = video('cv');
  const cb = blob('cv', 500);
  const queued = kr.enqueue(() => kr.put({ root: cv.root, video: 'cv', sha256: sha(cb), role: 'segment', rendition: '360p', bytes: cb, reason: 'watched' }));
  await flush();
  kr.close();
  let refusedNew = false;
  await kr.enqueue(async () => 1).catch(() => (refusedNew = true));
  unblock?.();
  await blocker;
  eq('store: a write queued before close commits', (await queued).kind, 'stored');
  eq('store: nothing new once closing', refusedNew, true);

  // The videos are read only when the cap may be passed.
  const bs = new MemBackend();
  const ks = new Keeper(bs, 20_000, { sha256: sha, now: () => now.t, claim: async (rs) => ({ held: new Set(rs), release: () => {} }) });
  const sv = video('scan');
  const putS = (label: string) => {
    const x = blob(label, 9_000);
    return ks.put({ root: sv.root, video: 'scan', sha256: sha(x), role: 'segment', rendition: '360p', bytes: x, reason: 'watched' });
  };
  await putS('scan1');
  eq('store: a file that fits reads no list of videos', [bs.scans, (await putS('scan2')).kind, bs.scans], [0, 'stored', 0]);
  eq('store: one that does not fit does', [(await putS('scan3')).kind, bs.scans > 0], ['full', true]);

  // Two tabs over one database: a removal in one is seen by the next put of the other.
  const bt = new MemBackend();
  const tabs = [0, 1].map(() => new Keeper(bt, 1 << 20, { sha256: sha, now: () => 5_000 })) as [Keeper, Keeper];
  const tv = video('tabs');
  const putT = (k: Keeper, i: number, gen: string | null) =>
    k.put({ root: tv.root, video: 'tabs', sha256: tv.segShas[i]!, role: 'segment', rendition: '360p', bytes: tv.segs[i]!, reason: 'watched', gen });
  const first = await putT(tabs[0], 0, null);
  const genA = first.kind === 'stored' ? first.gen : null;
  eq('tabs: a record has its id', typeof genA === 'string' && genA.length === 32, true);
  const second = await putT(tabs[0], 0, genA);
  eq('tabs: the same record is told again', [second.kind, second.kind === 'already' ? second.gen === genA : false], ['already', true]);
  await tabs[1].remove(tv.root);
  eq('tabs: a put after the other tab removed the video writes nothing', [(await putT(tabs[0], 1, genA)).kind, bt.count('files'), bt.count('videos'), await tabs[0].usage()], ['removed', 0, 0, 0]);
  const third = await putT(tabs[1], 2, null);
  eq('tabs: a session that started after it keeps, under a new id', [third.kind, third.kind === 'stored' && third.gen !== genA], ['stored', true]);
  eq('tabs: and the older one still writes nothing, the record being another', [(await putT(tabs[0], 1, genA)).kind, bt.count('files')], ['removed', 1]);

  // Two tabs that fill the store at once: the one that finds less room than it looked at looks again.
  const bg = new MemBackend();
  const claims: string[] = [];
  const full = [0, 1].map(() => new Keeper(bg, 16_000, { sha256: sha, now: () => 5_000, claim: async (rs) => (claims.push(...rs), { held: new Set(rs), release: () => {} }) })) as [Keeper, Keeper];
  const bytesOf = (label: string, n: number) => ({ root: video(label).root, video: label, b: blob(label, n) });
  const putG = (k: Keeper, x: { root: string; video: string; b: Uint8Array }) => k.put({ root: x.root, video: x.video, sha256: sha(x.b), role: 'segment', rendition: '360p', bytes: x.b, reason: 'watched' });
  const idle = bytesOf('g-idle', 10_000);
  await putG(new Keeper(bg, 16_000, { sha256: sha, now: () => 1_000 }), idle);
  const both = await Promise.all([putG(full[0], bytesOf('g-a', 4_000)), putG(full[1], bytesOf('g-b', 4_000))]);
  eq('tabs: both at once: both stored, the idle video gone', [both.map((r) => r.kind), (await full[0].list()).some((x) => x.root === idle.root), claims], [['stored', 'stored'], false, [idle.root]]);
  // And full is full: nothing to take is not looked for again and again.
  const bq = new MemBackend();
  const kq = new Keeper(bq, 16_000, { sha256: sha, now: () => 5_000, claim: async () => ({ held: new Set<string>(), release: () => {} }) });
  await putG(kq, idle);
  const txBefore = bq.transactions;
  eq('tabs: full when the store it looked at has no room', [(await putG(kq, bytesOf('g-c', 8_000))).kind, bq.transactions - txBefore], ['full', 2]);
  // A video to go that another tab swapped for another of its size: looked at again, that one goes.
  const bSwap = new MemBackend();
  const swapper = new Keeper(bSwap, 16_000, { sha256: sha, now: () => 1_000 });
  const sx = bytesOf('s-x', 10_000);
  const sy = bytesOf('s-y', 10_000);
  const sa = bytesOf('s-a', 8_000);
  await putG(swapper, sx);
  let swapped = false;
  const kSwap = new Keeper(bSwap, 16_000, {
    sha256: sha,
    now: () => 5_000,
    claim: async (rs) => {
      if (!swapped) {
        swapped = true;
        await swapper.remove(sx.root);
        await putG(swapper, sy);
      }
      return { held: new Set(rs), release: () => {} };
    },
  });
  eq('tabs: a victim swapped for one of its size: that one goes', [(await putG(kSwap, sa)).kind, (await kSwap.list()).map((x) => x.root)], ['stored', [sa.root]]);

  // When a video was played last never goes back: a touch another tab overtook, and a write.
  const bu = new MemBackend();
  const late = new Keeper(bu, 1 << 20, { sha256: sha, now: () => 100 });
  const newer = new Keeper(bu, 1 << 20, { sha256: sha, now: () => 200 });
  const ub = bytesOf('used', 500);
  const ub2 = { ...ub, b: blob('used2', 500) };
  await putG(newer, ub);
  await late.touch(ub.root);
  await putG(late, ub2);
  eq('tabs: an older touch or write leaves the newer time', (await late.list()).map((x) => x.playedAt), [200]);
  // A session's touch moves only the record it saw, and nothing once its page removed the video.
  const bTouch = new MemBackend();
  const tc = { t: 100 };
  const ta = new Keeper(bTouch, 1 << 20, { sha256: sha, now: () => tc.t });
  const tb = new Keeper(bTouch, 1 << 20, { sha256: sha, now: () => tc.t });
  const tw = bytesOf('touched', 500);
  const firstPut = await putG(ta, tw);
  const seenA = { gen: firstPut.kind === 'stored' ? firstPut.gen : null, mark: ta.removalMark(tw.root) };
  await tb.remove(tw.root);
  tc.t = 150;
  await putG(tb, tw);
  tc.t = 500;
  await ta.touch(tw.root, seenA);
  eq('tabs: a touch for a record another tab made anew changes nothing', (await ta.list()).map((x) => x.playedAt), [150]);
  const seenB = { gen: null, mark: tb.removalMark(tw.root) };
  await tb.remove(tw.root);
  tc.t = 300;
  const again = await putG(tb, tw);
  tc.t = 600;
  await tb.touch(tw.root, seenB);
  eq('tabs: nor one from before this page removed it', (await tb.list()).map((x) => x.playedAt), [300]);
  await tb.touch(tw.root, { gen: again.kind === 'stored' ? again.gen : null, mark: tb.removalMark(tw.root) });
  eq('tabs: the record a session saw is touched', (await tb.list()).map((x) => x.playedAt), [600]);

  // A page without Web Locks takes nothing and is never heard.
  const nav = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  Object.defineProperty(globalThis, 'navigator', { value: {}, configurable: true });
  eq('no Web Locks: nothing can be told, nothing is taken, no hold is granted', [canTellTabs(), (await claimRoots([ub.root])).held.size, await holdPlaying(ub.root).granted], [false, 0, false]);
  if (nav) Object.defineProperty(globalThis, 'navigator', nav);

  // Held is recorded in the commit that completes the rendition, and only then.
  const kh = new Keeper(new MemBackend(), 1 << 20, { sha256: sha, now: () => now.t });
  const h = video('h');
  const members = [h.root, h.masterSha, h.playlistSha, h.initSha, ...h.segShas];
  const order: [Uint8Array, 'hashlist' | 'playlist-master' | 'playlist' | 'init' | 'segment'][] = [
    [h.hashList, 'hashlist'], [h.master, 'playlist-master'], [h.playlist, 'playlist'], [h.init, 'init'], ...h.segs.map((s): [Uint8Array, 'segment'] => [s, 'segment']),
  ];
  let states: string[] = [];
  for (const [b, role] of order) {
    const r = await kh.put({ root: h.root, video: 'h', sha256: sha(b), role, rendition: role === 'init' || role === 'segment' ? '360p' : null, bytes: b, reason: 'watched', completes: [{ id: '360p', members }] });
    if (r.kind === 'stored') states.push(r.renditions.find((x) => x.id === '360p')?.state ?? '-');
  }
  eq('store: filling until the last file, then held', states, ['-', '-', '-', 'filling', 'filling', 'filling', 'filling', 'held']);
  await kh.drop(h.root, h.segShas[2]!);
  eq('store: a dropped file makes its rendition filling again', (await kh.video(h.root))?.renditions, [{ id: '360p', state: 'filling', reasons: ['watched'] }]);
}

async function sessionChecks(): Promise<void> {
  const be = new MemBackend();
  const keeper = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
  const v = video('s');
  const states: string[] = [];
  const session = async (minimumSeconds: number) => {
    const s = new KeepSession({ keeper, root: v.root, minimumSeconds, sha256: sha, onState: (st) => states.push(st) });
    await s.start();
    s.learnList(v.list);
    s.learnPlaylist(new TextDecoder().decode(v.playlist), '360p');
    s.meshOn = true;
    const el = new FakeVideo();
    s.attach(el);
    return { s, el };
  };
  const layout = { init: v.initSha, segments: v.segShas };
  eq('session: playlist layout', playlistLayout(new TextDecoder().decode(v.playlist)), layout);
  const plain = new TextDecoder().decode(v.playlist).replace(/URI="([^"]*)"/, 'URI=$1');
  eq('session: playlist layout, the init named without quotes', [plain.includes(`URI=${v.initSha}`), playlistLayout(plain)], [true, layout]);
  // Read in one pass, this takes a fraction of a second; looked through for every file, many of them.
  const thumbs = Array.from({ length: 60_000 }, (_, i) => ({ sha256: i.toString(16).padStart(64, '0'), role: 'thumb', size: 1 }));
  const long = new KeepSession({ keeper, root: v.root, minimumSeconds: 30, sha256: sha });
  const started = performance.now();
  long.learnList({ ...v.list, files: [...v.list.files, ...thumbs] });
  eq('session: a long hash list is read in one pass', performance.now() - started < 2_000, true);

  // ---- a first play: under the minimum nothing is written ----
  const { s, el } = await session(30);
  s.delivered(want(v.root, v.root, 'hashlist', ''), v.hashList, 'https://o.test');
  s.delivered(want(v.root, v.masterSha, 'playlist-master', 'm3u8'), v.master, 'https://o.test');
  s.delivered(want(v.root, v.playlistSha, 'playlist', 'm3u8'), v.playlist, 'https://o.test');
  s.delivered(want(v.root, v.initSha, 'init', 'mp4', '360p'), v.init, 'https://o.test');
  const st = s.segmentStorage();
  await st.initialize(core, stream, stream);
  const changed: string[] = [];
  st.setSegmentChangeCallback((id) => changed.push(id));
  st.onSegmentRequested(v.root, v.swarm, 0, 0, 4, 'main', false);
  st.onPlaybackUpdated(0, 1);
  // The engine's quirk: a segment stored under the stream last requested, which need not be its
  // own: it is placed by its bytes.
  await st.storeSegment(v.root, 'nfx:test:another/720p', 0, v.segs[0]!.slice().buffer, 0, 4, 'main', false);
  await st.storeSegment(v.root, v.swarm, 1, v.segs[1]!.slice().buffer, 4, 8, 'main', false);
  eq('session: segments placed by their own bytes', [st.hasSegment(v.root, v.swarm, 0), st.hasSegment(v.root, v.swarm, 1), st.hasSegment(v.root, 'nfx:test:another/720p', 0)], [true, true, false]);
  eq('session: the change callback names the segment\'s own stream', changed, [v.swarm, v.swarm]);
  const ramMiB = (v.segs[0]!.byteLength + v.segs[1]!.byteLength) / MiB;
  eq('session: usage is RAM, as the engine counts it', st.getUsage(), { totalCapacity: 512, usedCapacity: ramMiB });
  el.play(10);
  el.seek(200);
  el.play(5);
  el.seek(20);
  await flush();
  eq('session: seeks count nothing', s.stats().playedSeconds, 15);
  eq('session: waiting under the minimum', s.stats().state, 'waiting');
  await keeper.idle();
  eq('session: nothing written under the minimum', [be.count('bytes'), be.count('files'), be.count('videos'), be.count('meta')], [0, 0, 0, 0]);
  // The keep tier serves what the session holds in RAM, written or not.
  eq('session: the RAM copy serves the keep tier', sha((await s.get(want(v.root, v.initSha, 'init', 'mp4', '360p'), () => true, new AbortController().signal))!), v.initSha);

  // A session that ends under the minimum leaves nothing.
  const short = await session(30);
  short.s.delivered(want(v.root, v.root, 'hashlist', ''), v.hashList, 'https://o.test');
  short.el.play(29);
  short.s.close();
  short.el.play(5);
  await keeper.idle();
  eq('session: ended under the minimum: nothing written', [be.count('files'), states.includes('keeping')], [0, false]);

  // ---- past the minimum: everything held is written, and what comes later ----
  el.play(15);
  await flush();
  eq('session: keeping at the minimum', s.stats().state, 'keeping');
  await keeper.idle();
  await flush();
  const stored = await keeper.storedShas(v.root);
  eq('session: the start-up files and the RAM segments written', [v.root, v.masterSha, v.playlistSha, v.initSha, v.segShas[0], v.segShas[1]].map((x) => stored.has(x!)), [true, true, true, true, true, true]);
  st.onPlaybackUpdated(8, 1);
  await st.storeSegment(v.root, v.swarm, 2, v.segs[2]!.slice().buffer, 8, 12, 'main', false);
  await keeper.idle();
  await flush();
  eq('session: a later segment is written as it comes', (await keeper.storedShas(v.root)).has(v.segShas[2]!), true);
  eq('session: written count', s.stats().written, 7);
  eq('session: not held: a segment is missing', s.stats().held, []);
  await st.storeSegment(v.root, v.swarm, 3, v.segs[3]!.slice().buffer, 12, 16, 'main', false);
  await keeper.idle();
  await flush();
  eq('session: held once the last file is stored', s.stats().held, ['360p']);
  // The engine's destroy and the session's end delete nothing.
  st.destroy();
  s.close();
  await keeper.idle();
  eq('session: destroy keeps every file', (await keeper.storedShas(v.root)).size, 8);

  // ---- a second session: from the store, RAM usage only, a tampered file refused ----
  const two = await session(30);
  const st2 = two.s.segmentStorage();
  await st2.initialize(core, stream, stream);
  st2.setSegmentChangeCallback(() => {});
  st2.onSegmentRequested(v.root, v.swarm, 0, 0, 4, 'main', false);
  st2.onPlaybackUpdated(0, 1);
  eq('replay: every segment held, from the store', [0, 1, 2, 3].map((i) => st2.hasSegment(v.root, v.swarm, i)), [true, true, true, true]);
  eq('replay: usage counts RAM only, not the store', st2.getUsage(), { totalCapacity: 512, usedCapacity: 0 });
  eq('replay: a held rendition\'s stored segments are announced', st2.getStoredSegmentIds(v.root, v.swarm).sort(), [0, 1, 2, 3]);
  eq('replay: a segment read from the store', sha(new Uint8Array((await st2.getSegmentData(v.root, v.swarm, 1))!)), v.segShas[1]);
  // Flip one byte of a stored segment and of the init, as other code of the page could.
  for (const x of [v.segShas[2]!, v.initSha]) {
    const k = `${v.root}/${x}`;
    const b = new Uint8Array(be.data.get('bytes')!.get(k) as ArrayBuffer);
    b[b.length - 1] = b[b.length - 1]! ^ 0x80;
    be.data.get('bytes')!.set(k, b.buffer);
  }
  eq('replay: a tampered segment is refused (the engine fetches it)', await st2.getSegmentData(v.root, v.swarm, 2), undefined);
  eq('replay: and no longer held', st2.hasSegment(v.root, v.swarm, 2), false);
  // The tampered init through the tiers: refused by the keep tier, fetched over HTTP, written again.
  const asked: string[] = [];
  const env: SourcesEnv = {
    fetch: async (url) => {
      asked.push(url);
      const name = url.slice(url.lastIndexOf('/') + 1);
      const b = v.bySha.get(name.slice(0, name.indexOf('.')));
      return b ? new Response(b.slice()) : new Response(null, { status: 404 });
    },
    now: () => Date.now(),
    sleep: (ms) => new Promise((r) => setTimeout(r, ms)),
  };
  const sources = new SessionSources(v.root, [{ url: 'https://o.test' }], { providers: [two.s], env });
  sources.learnFiles(v.files, v.masterSha);
  two.el.play(31);
  await flush();
  const initPath = `${v.root}/${v.initSha}.mp4`;
  const got = await sources.get(initPath, (b) => sha(b) === v.initSha);
  eq('replay: the tampered init came from HTTP', [got.source, asked], ['https://o.test', [`https://o.test/${initPath}`]]);
  await keeper.idle();
  await flush();
  eq('replay: refused twice', two.s.stats().refused, 2);
  eq('replay: the init is stored again, right', sha((await keeper.read(v.root, v.initSha)).bytes!), v.initSha);
  // The keep tier now serves it: HTTP is not asked.
  const again = await sources.get(initPath, (b) => sha(b) === v.initSha);
  eq('replay: next time from the keep tier', [again.source, asked.length], ['keep:', 1]);
  eq('replay: the playlist from the keep tier', (await sources.get(`${v.root}/${v.playlistSha}.m3u8`, (b) => sha(b) === v.playlistSha)).source, 'keep:');
  eq('replay: the master by its fixed name', (await sources.get(`${v.root}/master.m3u8`, (b) => sha(b) === v.masterSha)).source, 'keep:');
  eq('replay: the hash list by its root', (await sources.get(v.root, (b) => sha(b) === v.root, undefined, true)).source, 'keep:');
  // Bytes that are the file but fail a request's own check (a hash list bound to another
  // manifest) are a miss for that request, and stay.
  eq('replay: a request\'s own check refuses: a miss', await two.s.readFile(v.root, () => false), null);
  eq('replay: and the stored copy stays, not counted as refused', [(await keeper.storedShas(v.root)).has(v.root), two.s.stats().refused], [true, 2]);
  two.s.close();

  // A hold other tabs never see (not granted in time, or refused): the store is left alone.
  for (const [what, granted] of [
    ['never granted', new Promise<boolean>(() => {})],
    ['refused', Promise.resolve(false)],
  ] as const) {
    const bn = new MemBackend();
    const kn = new Keeper(bn, 1 << 20, { sha256: sha, now: () => 1, hold: () => ({ granted, release: () => {} }), holdWaitMs: 20 });
    await kn.put({ root: v.root, video: v.list.video, sha256: v.initSha, role: 'init', rendition: '360p', bytes: v.init, reason: 'watched' });
    const sn = new KeepSession({ keeper: kn, root: v.root, minimumSeconds: 1, sha256: sha });
    await sn.start();
    sn.learnList(v.list);
    const eln = new FakeVideo();
    sn.attach(eln);
    eln.play(3);
    sn.delivered(want(v.root, v.masterSha, 'playlist-master', 'm3u8'), v.master, 'https://o.test');
    await kn.idle();
    await flush();
    eq(`session: a hold ${what}: failed`, sn.stats().state, 'failed');
    eq(`session: a hold ${what}: nothing read from the store, nothing written`, [await sn.readFile(v.initSha), bn.count('files')], [null, 1]);
    sn.close();
  }

  // A file of a held rendition whose bytes are gone: whichever comes first, the read or the
  // file from another tier, it ends stored and the rendition held again.
  const be4 = new MemBackend();
  const k4 = new Keeper(be4, 1 << 24, { sha256: sha, now: () => 1 });
  const members4 = [v.root, v.masterSha, v.playlistSha, v.initSha, ...v.segShas];
  const all4: [Uint8Array, 'hashlist' | 'playlist-master' | 'playlist' | 'init' | 'segment'][] = [
    [v.hashList, 'hashlist'], [v.master, 'playlist-master'], [v.playlist, 'playlist'], [v.init, 'init'], ...v.segs.map((x): [Uint8Array, 'segment'] => [x, 'segment']),
  ];
  for (const [b, role] of all4) {
    await k4.put({ root: v.root, video: v.list.video, sha256: sha(b), role, rendition: role === 'init' || role === 'segment' ? '360p' : null, bytes: b, reason: 'watched', completes: [{ id: '360p', members: members4 }] });
  }
  const s4 = new KeepSession({ keeper: k4, root: v.root, minimumSeconds: 1, sha256: sha });
  await s4.start();
  s4.learnList(v.list);
  s4.learnPlaylist(new TextDecoder().decode(v.playlist), '360p');
  const el4 = new FakeVideo();
  s4.attach(el4);
  el4.play(2);
  await flush();
  eq('lost: held, keeping', [s4.stats().held, s4.stats().state], [['360p'], 'keeping']);
  const seg1Key = `${v.root}/${v.segShas[1]}`;
  // The read first: a miss, the rendition not held; then HTTP's copy: stored, held again.
  be4.data.get('bytes')!.delete(seg1Key);
  eq('lost: the read first: a miss', await s4.readFile(v.segShas[1]!), null);
  eq('lost: and the rendition is not held', s4.stats().held, []);
  s4.delivered(want(v.root, v.segShas[1]!, 'segment', 'm4s', '360p'), v.segs[1]!, 'https://o.test');
  await k4.idle();
  await flush();
  eq('lost: then the file from HTTP: stored, held again', [(await k4.storedShas(v.root)).has(v.segShas[1]!), s4.stats().held], [true, ['360p']]);
  // HTTP's copy first (the keep tier slow), the read after: put right in place, nothing lost.
  be4.data.get('bytes')!.delete(seg1Key);
  s4.delivered(want(v.root, v.segShas[1]!, 'segment', 'm4s', '360p'), v.segs[1]!, 'https://o.test');
  await k4.idle();
  await flush();
  eq('lost: HTTP first: the bytes are back', be4.data.get('bytes')!.has(seg1Key), true);
  eq('lost: and the read after it gets them', sha((await s4.readFile(v.segShas[1]!))!), v.segShas[1]);
  eq('lost: still held', s4.stats().held, ['360p']);
  s4.close();

  // A segment the engine stored before the minimum, and let go before it: still written at the minimum.
  const k3 = new Keeper(new MemBackend(), 1 << 24, { sha256: sha, now: () => 1 });
  const s3 = new KeepSession({ keeper: k3, root: v.root, minimumSeconds: 5, sha256: sha });
  await s3.start();
  s3.learnList(v.list);
  s3.learnPlaylist(new TextDecoder().decode(v.playlist), '360p');
  s3.meshOn = true;
  const el3 = new FakeVideo();
  s3.attach(el3);
  const st3 = s3.segmentStorage();
  await st3.initialize(core, stream, stream);
  st3.onSegmentRequested(v.root, v.swarm, 0, 0, 4, 'main', false);
  st3.onPlaybackUpdated(0, 1);
  await st3.storeSegment(v.root, v.swarm, 0, v.segs[0]!.slice().buffer, 0, 4, 'main', false);
  eq('session: a held segment counts nowhere in the engine\'s usage but its own', st3.getUsage().usedCapacity, v.segs[0]!.byteLength / MiB);
  st3.destroy();
  el3.play(6);
  await flush();
  await k3.idle();
  await flush();
  eq('session: a segment the engine let go before the minimum is written at it', (await k3.storedShas(v.root)).has(v.segShas[0]!), true);
  s3.close();
}

/** A session over `keeper` that has learnt `v`, its clock driven by hand. */
async function sessionOf(keeper: Keeper, v: ReturnType<typeof video>, minimumSeconds: number, clock: { t: number }, limits: { deadlineMs?: number; giveUpMs?: number } = {}) {
  const s = new KeepSession({ keeper, root: v.root, minimumSeconds, sha256: sha, now: () => clock.t, ...limits });
  await s.start();
  s.learnList(v.list);
  s.learnPlaylist(new TextDecoder().decode(v.playlist), '360p');
  const el = new FakeVideo();
  s.attach(el);
  return { s, el };
}

async function reviewChecks(): Promise<void> {
  const v = video('r');
  const role = (b: Uint8Array): 'hashlist' | 'playlist-master' | 'playlist' | 'init' | 'segment' =>
    b === v.hashList ? 'hashlist' : b === v.master ? 'playlist-master' : b === v.playlist ? 'playlist' : b === v.init ? 'init' : 'segment';
  const every = [v.hashList, v.master, v.playlist, v.init, ...v.segs];
  const members = [v.root, v.masterSha, v.playlistSha, v.initSha, ...v.segShas];
  const store = async (k: Keeper, b: Uint8Array) =>
    k.put({ root: v.root, video: v.list.video, sha256: sha(b), role: role(b), rendition: role(b) === 'init' || role(b) === 'segment' ? '360p' : null, bytes: b, reason: 'watched', completes: [{ id: '360p', members }] });
  const abortSoon = (ms: number): AbortSignal => {
    const c = new AbortController();
    setTimeout(() => c.abort(), ms);
    return c.signal;
  };

  {
    // A tab that removes a video another tab plays: that session writes nothing more of it.
    const be = new MemBackend();
    const a = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const b = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const clock = { t: 0 };
    const states: string[] = [];
    const s = new KeepSession({ keeper: a, root: v.root, minimumSeconds: 1, sha256: sha, now: () => clock.t, onState: (st) => states.push(st) });
    await s.start();
    s.learnList(v.list);
    s.learnPlaylist(new TextDecoder().decode(v.playlist), '360p');
    const el = new FakeVideo();
    s.attach(el);
    el.play(2);
    s.delivered(want(v.root, v.root, 'hashlist', ''), v.hashList, 'https://o.test');
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), v.segs[0]!, 'https://o.test');
    await a.idle();
    await flush();
    eq('removed elsewhere: keeping', [s.stats().state, s.stats().written], ['keeping', 2]);
    await b.remove(v.root);
    s.delivered(want(v.root, v.segShas[1]!, 'segment', 'm4s', '360p'), v.segs[1]!, 'https://o.test');
    s.delivered(want(v.root, v.segShas[2]!, 'segment', 'm4s', '360p'), v.segs[2]!, 'https://o.test');
    await a.idle();
    await flush();
    eq('removed elsewhere: nothing more is written, and the session says so', [s.stats().state, s.stats().written, be.count('files'), be.count('videos'), states.filter((x) => x === 'removed').length], ['removed', 2, 0, 0, 1]);
    s.close();
    const again = await sessionOf(a, v, 1, clock);
    again.el.play(2);
    again.s.delivered(want(v.root, v.segShas[1]!, 'segment', 'm4s', '360p'), v.segs[1]!, 'https://o.test');
    await a.idle();
    await flush();
    eq('removed elsewhere: a later play keeps', [again.s.stats().state, be.count('files')], ['keeping', 1]);
    again.s.close();
  }
  {
    // The same for a session that had written nothing yet: it saw the record when it started.
    const be = new MemBackend();
    const a = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const b = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const x of [v.hashList, v.master]) await store(a, x);
    const { s, el } = await sessionOf(a, v, 1, { t: 0 });
    await b.remove(v.root);
    el.play(2);
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), v.segs[0]!, 'https://o.test');
    await a.idle();
    await flush();
    eq('removed elsewhere, before anything was written: nothing is', [s.stats().state, s.stats().written, be.count('files')], ['removed', 0, 0]);
    s.close();
  }
  {
    // The only file of the video was damaged: dropping it takes the record, which is no removal.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const { s, el } = await sessionOf(k, v, 1, { t: 0 });
    el.play(2);
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), v.segs[0]!, 'https://o.test');
    await k.idle();
    await flush();
    const key0 = `${v.root}/${v.segShas[0]}`;
    const stored = new Uint8Array(be.data.get('bytes')!.get(key0) as ArrayBuffer);
    stored[0] = stored[0]! ^ 1;
    be.data.get('bytes')!.set(key0, stored.buffer);
    const damaged = s.readFile(v.segShas[0]!);
    // A write already queued when the damaged copy goes: no removal for it either.
    s.delivered(want(v.root, v.segShas[1]!, 'segment', 'm4s', '360p'), v.segs[1]!, 'https://o.test');
    eq('damaged: refused', await damaged, null);
    eq('damaged: counted', s.stats().refused, 1);
    await flush();
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), v.segs[0]!, 'https://o.test');
    await k.idle();
    await flush();
    eq('damaged: stored again, the session still keeps', [s.stats().state, (await k.storedShas(v.root)).size], ['keeping', 2]);
    s.close();
  }
  {
    // The same with the bytes gone under the only entry.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const { s, el } = await sessionOf(k, v, 1, { t: 0 });
    el.play(2);
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), v.segs[0]!, 'https://o.test');
    await k.idle();
    await flush();
    be.data.get('bytes')!.delete(`${v.root}/${v.segShas[0]}`);
    eq('gone: a miss, the entry with it, the record not', [await s.readFile(v.segShas[0]!), be.count('files'), be.count('videos')], [null, 0, 1]);
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), v.segs[0]!, 'https://o.test');
    await k.idle();
    await flush();
    eq('gone: stored again, the session still keeps', [s.stats().state, (await k.storedShas(v.root)).size], ['keeping', 1]);
    s.close();
  }
  {
    // Another tab drops the only, damaged file: no removal for this one either.
    const be = new MemBackend();
    const a = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const b = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const { s, el } = await sessionOf(a, v, 1, { t: 0 });
    el.play(2);
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), v.segs[0]!, 'https://o.test');
    await a.idle();
    await flush();
    be.data.get('bytes')!.delete(`${v.root}/${v.segShas[0]}`);
    eq('dropped elsewhere: the other tab finds it gone', (await b.read(v.root, v.segShas[0]!)).bytes, null);
    s.delivered(want(v.root, v.segShas[1]!, 'segment', 'm4s', '360p'), v.segs[1]!, 'https://o.test');
    await a.idle();
    await flush();
    eq('dropped elsewhere: this one keeps on', [s.stats().state, be.count('files')], ['keeping', 1]);
    // This tab drops it, the other keeps the video again and then removes it: that is a removal.
    be.data.get('bytes')!.delete(`${v.root}/${v.segShas[1]}`);
    eq('dropped here: gone', await s.readFile(v.segShas[1]!), null);
    await store(b, v.segs[2]!);
    await b.remove(v.root);
    s.delivered(want(v.root, v.segShas[3]!, 'segment', 'm4s', '360p'), v.segs[3]!, 'https://o.test');
    await a.idle();
    await flush();
    eq('dropped here, then removed elsewhere: nothing more is written', [s.stats().state, be.count('files'), be.count('videos')], ['removed', 0, 0]);
    s.close();
  }
  {
    // Start: files and rendition of one moment, in one transaction.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const b of every) await store(k, b);
    const before = be.transactions;
    const { s } = await sessionOf(k, v, 1, { t: 0 });
    eq('start: one transaction', [be.transactions - before, s.stats().held], [1, ['360p']]);
    s.close();
  }
  {
    // A file another session wrote while this one played: the last file of this one still makes the rendition held.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const b of [v.hashList, v.master, v.playlist, v.init, v.segs[0]!]) await store(k, b);
    const { s, el } = await sessionOf(k, v, 1, { t: 0 });
    el.play(2);
    // Another session of the origin writes two more, with no rendition to complete: this one does not know them.
    for (const i of [1, 2]) await new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 }).put({ root: v.root, video: v.list.video, sha256: v.segShas[i]!, role: 'segment', rendition: '360p', bytes: v.segs[i]!, reason: 'watched' });
    s.delivered(want(v.root, v.segShas[3]!, 'segment', 'm4s', '360p'), v.segs[3]!, 'https://o.test');
    await k.idle();
    await flush();
    eq('held: the store decides, not what the session wrote', s.stats().held, ['360p']);
    const st = s.segmentStorage();
    await st.initialize(core, stream, stream);
    eq('held: the other session\'s segments are announced', st.getStoredSegmentIds(v.root, v.swarm), [0, 1, 2, 3]);
    const read = await Promise.all([1, 2].map((i) => st.getSegmentData(v.root, v.swarm, i)));
    eq('held: and read', read.map((b) => (b === undefined ? null : sha(new Uint8Array(b)))), [v.segShas[1], v.segShas[2]]);
    s.close();
  }
  {
    // The engine hears of it when a rendition turns held: the segments of other sessions are to be announced.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const b of [v.hashList, v.master, v.playlist, v.segs[0]!, v.segs[1]!, v.segs[2]!, v.segs[3]!]) await store(k, b);
    const { s, el } = await sessionOf(k, v, 1, { t: 0 });
    const st = s.segmentStorage();
    await st.initialize(core, stream, stream);
    const told: string[] = [];
    st.setSegmentChangeCallback((id) => told.push(id));
    el.play(2);
    eq('held: not yet, the init is missing', [st.getStoredSegmentIds(v.root, v.swarm), told], [[], []]);
    s.delivered(want(v.root, v.initSha, 'init', 'mp4', '360p'), v.init, 'https://o.test');
    await k.idle();
    await flush();
    eq('held: the engine is told, and has them', [told, st.getStoredSegmentIds(v.root, v.swarm)], [[v.swarm], [0, 1, 2, 3]]);
    s.close();
  }
  {
    // Another tab drops a file of a rendition held here, and this session puts it back: held again.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const other = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const b of every) await store(k, b);
    const { s, el } = await sessionOf(k, v, 1, { t: 0 });
    el.play(2);
    eq('held again: held at the start', s.stats().held, ['360p']);
    await other.drop(v.root, v.segShas[2]!);
    eq('held again: the other tab left it filling', (await k.video(v.root))?.renditions.map((r) => r.state), ['filling']);
    s.delivered(want(v.root, v.segShas[2]!, 'segment', 'm4s', '360p'), v.segs[2]!, 'https://o.test');
    await k.idle();
    await flush();
    eq('held again: put back here, whole again', [(await k.video(v.root))?.renditions.map((r) => r.state), s.stats().held], [['held'], ['360p']]);
    s.close();
  }
  {
    // At the minimum a session touches the record it saw, not one another tab made anew.
    const be = new MemBackend();
    const tc = { t: 100 };
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => tc.t });
    const other = new Keeper(be, 1 << 24, { sha256: sha, now: () => tc.t });
    await store(k, v.segs[0]!);
    const { s, el } = await sessionOf(k, v, 1, { t: 0 });
    await other.remove(v.root);
    tc.t = 150;
    await store(other, v.segs[1]!);
    tc.t = 500;
    el.play(2);
    await k.idle();
    await flush();
    eq('touch: a session touches only the record it saw', [s.stats().state, (await k.list()).map((x) => x.playedAt)], ['keeping', [150]]);
    s.close();
  }
  {
    // A copy in the store that another tier beat stays known: the next request reads it.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const b of every) await store(k, b);
    const { s } = await sessionOf(k, v, 60, { t: 0 });
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), new Uint8Array(PENDING_MAX_BYTES + 1), 'https://o.test');
    eq('slow copy: still read, with no room in memory for the other', [sha((await s.readFile(v.segShas[0]!)) ?? ''), s.stats().leftOut], [v.segShas[0], 0]);
    s.close();
  }
  {
    // The play clock: a late `timeupdate` counts in full; a jump with no seek event does not.
    const k = new Keeper(new MemBackend(), 1 << 24, { sha256: sha, now: () => 1 });
    const clock = { t: 0 };
    const { s, el } = await sessionOf(k, v, 30, clock);
    const step = (media: number, ms: number): void => {
      clock.t += ms;
      el.currentTime += media;
      el.dispatchEvent(new Event('timeupdate'));
    };
    step(0.25, 250);
    step(3, 3_000);
    eq('clock: a timeupdate three seconds late counts three', s.stats().playedSeconds, 3.3);
    step(40, 250);
    eq('clock: forty seconds of media in a quarter second is a jump', s.stats().playedSeconds, 3.3);
    el.playbackRate = 4;
    step(8, 2_000);
    eq('clock: at four times the rate, eight in two seconds', s.stats().playedSeconds, 11.3);
    el.playbackRate = 1;
    step(-2, 250);
    eq('clock: backward counts nothing', s.stats().playedSeconds, 11.3);
    s.close();
  }
  {
    // Over the memory held before the minimum: left out, said so, and kept when it comes again.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    const { s, el } = await sessionOf(k, v, 5, { t: 0 });
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), new Uint8Array(PENDING_MAX_BYTES + 1), 'https://o.test');
    s.delivered(want(v.root, v.segShas[1]!, 'segment', 'm4s', '360p'), v.segs[1]!, 'https://o.test');
    eq('left out: one file, the other held', s.stats().leftOut, 1);
    el.play(6);
    await k.idle();
    await flush();
    eq('left out: not written at the minimum', [(await k.storedShas(v.root)).has(v.segShas[0]!), (await k.storedShas(v.root)).has(v.segShas[1]!)], [false, true]);
    s.delivered(want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p'), v.segs[0]!, 'https://o.test');
    await k.idle();
    await flush();
    eq('left out: written when it comes again', [s.stats().leftOut, (await k.storedShas(v.root)).has(v.segShas[0]!)], [0, true]);
    s.close();
  }
  {
    // Aborts and stalls.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const b of every) await store(k, b);
    const { s } = await sessionOf(k, v, 1, { t: 0 }, { giveUpMs: 60 });
    const w = want(v.root, v.initSha, 'init', 'mp4', '360p');
    const off = new AbortController();
    off.abort();
    eq('abort: asked after it, null', await s.get(w, () => true, off.signal), null);
    const st = s.segmentStorage();
    await st.initialize(core, stream, stream);
    await st.storeSegment(v.root, v.swarm, 0, v.segs[0]!.slice().buffer, 0, 4, 'main', false);
    const w0 = want(v.root, v.segShas[0]!, 'segment', 'm4s', '360p');
    eq('abort: a copy in memory too', [await s.get(w0, () => true, off.signal), (await s.get(w0, () => true, new AbortController().signal)) !== null], [null, true]);
    let open: () => void = () => {};
    be.hold = new Promise<void>((r) => (open = r));
    const from0 = s.stats().fromStore;
    eq('abort: while the disk is slow: null at once', await s.get(w, () => true, abortSoon(20)), null);
    eq('stall: a read waited for so long and no longer', await s.readWithin(v.initSha, () => true, 20), null);
    eq('stall: the keep tier gives up by itself', await s.get(w, () => true, new AbortController().signal), null);
    be.hold = null;
    open();
    await flush();
    const later = await s.readWithin(v.initSha, () => true, 1_000);
    eq('abort: bytes that came too late are not counted as given', [s.stats().fromStore - from0, later !== null], [1, true]);
    s.close();
  }
  {
    // A read that finds the copy gone, while the engine stored a good one: that one repairs the store.
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const b of every) await store(k, b);
    const { s, el } = await sessionOf(k, v, 1, { t: 0 });
    el.play(2);
    s.meshOn = true;
    const st = s.segmentStorage();
    await st.initialize(core, stream, stream);
    be.data.get('bytes')!.delete(`${v.root}/${v.segShas[1]}`);
    let open: () => void = () => {};
    be.hold = new Promise<void>((r) => (open = r));
    const reading = s.readFile(v.segShas[1]!);
    await flush();
    await st.storeSegment(v.root, v.swarm, 1, v.segs[1]!.slice().buffer, 4, 8, 'main', false);
    be.hold = null;
    open();
    eq('repair: the read that found nothing gets the engine\'s copy', sha((await reading) ?? ''), v.segShas[1]);
    eq('repair: and the segment is still on disk', s.onDisk(v.segShas[1]!), true);
    await k.idle();
    await flush();
    await k.idle();
    await flush();
    eq('repair: the engine\'s copy is in the store, the rendition held', [be.data.get('bytes')!.has(`${v.root}/${v.segShas[1]}`), s.stats().held], [true, ['360p']]);
    s.close();
  }
}

/** A stored segment the disk is slow to give, and the start files of `open()`'s probes. */
async function stallChecks(): Promise<void> {
  const v = video('stall');
  const role = (b: Uint8Array): 'hashlist' | 'playlist-master' | 'playlist' | 'init' | 'segment' =>
    b === v.hashList ? 'hashlist' : b === v.master ? 'playlist-master' : b === v.playlist ? 'playlist' : b === v.init ? 'init' : 'segment';
  const all = [v.hashList, v.master, v.playlist, v.init, ...v.segs];
  const members = [v.root, v.masterSha, v.playlistSha, v.initSha, ...v.segShas];
  const filled = async (files: Uint8Array[] = all): Promise<[MemBackend, Keeper]> => {
    const be = new MemBackend();
    const k = new Keeper(be, 1 << 24, { sha256: sha, now: () => 1 });
    for (const b of files) await k.put({ root: v.root, video: v.list.video, sha256: sha(b), role: role(b), rendition: role(b) === 'init' || role(b) === 'segment' ? '360p' : null, bytes: b, reason: 'watched', completes: [{ id: '360p', members }] });
    return [be, k];
  };
  {
    const [be, k] = await filled();
    const { s } = await sessionOf(k, v, 60, { t: 0 }, { deadlineMs: 30 });
    const st = s.segmentStorage();
    await st.initialize(core, stream, stream);
    st.setSegmentChangeCallback(() => {});
    const has = () => [0, 1].map((i) => st.hasSegment(v.root, v.swarm, i));
    st.onSegmentRequested(v.root, v.swarm, 0, 0, 4, 'main', false);
    eq('slow disk: the segments are here', has(), [true, true]);
    let open: () => void = () => {};
    be.hold = new Promise<void>((r) => (open = r));
    eq('slow disk: a read that does not answer in time is handed on', await st.getSegmentData(v.root, v.swarm, 0), undefined);
    // The engine's queue takes only segments the storage does not have.
    eq('slow disk: so the engine may fetch it, and the ones after it', has(), [false, false]);
    st.onSegmentRequested(v.root, v.swarm, 1, 4, 8, 'main', false);
    eq('slow disk: still, while the read is overdue', has(), [false, false]);
    let reads = 0;
    const readNow = k.read.bind(k);
    k.read = (root: string, sha256: string) => (reads++, readNow(root, sha256));
    eq('slow disk: a peer\'s request meanwhile starts no read', [await st.getSegmentData(v.root, v.swarm, 1), reads], [undefined, 0]);
    be.hold = null;
    open();
    await flush();
    eq('slow disk: and until the engine next asks (a request handed on is not skipped)', has(), [false, false]);
    st.onSegmentRequested(v.root, v.swarm, 1, 4, 8, 'main', false);
    const got = await st.getSegmentData(v.root, v.swarm, 1);
    eq('slow disk: then the store is asked again; nothing was lost', [has(), got === undefined ? null : sha(new Uint8Array(got)), s.stats().held, s.stats().refused], [[true, true], v.segShas[1], ['360p'], 0]);
    eq('slow disk: the late bytes were not counted as given', s.stats().fromStore, 1);
    s.close();
  }
  {
    // The probes' files: the text of a playlist held here, with its init when that is too.
    const [be, k] = await filled();
    const { s } = await sessionOf(k, v, 60, { t: 0 }, { deadlineMs: 30 });
    const asked = [{ id: '360p', playlist: v.playlistSha }, { id: '720p', playlist: 'f'.repeat(64) }];
    const verify = (playlist: string, bytes: Uint8Array): boolean => playlist === sha(bytes);
    const here = await s.startFiles(asked, verify);
    eq('start files: what the store holds', [[...here.keys()], here.get('360p')?.text === new TextDecoder().decode(v.playlist), here.get('360p')?.init], [['360p'], true, v.initSha]);
    // As of a player that knew fewer rules: its bytes are right, so it stays in the store.
    eq('start files: a playlist that is refused now is not one', [(await s.startFiles(asked, () => false)).size, s.stats().refused, (await s.startFiles(asked, verify)).size], [0, 0, 1]);
    let open: () => void = () => {};
    be.hold = new Promise<void>((r) => (open = r));
    const t0 = performance.now();
    eq('start files: a store that does not answer holds nothing, in one deadline', [(await s.startFiles(asked, verify)).size, performance.now() - t0 < 1_000], [0, true]);
    be.hold = null;
    open();
    await flush();
    const off = new AbortController();
    off.abort();
    eq('start files: none once aborted', (await s.startFiles(asked, verify, off.signal)).size, 0);
    s.close();
    const [, k2] = await filled([v.hashList, v.master, v.playlist, ...v.segs]);
    const two = await sessionOf(k2, v, 60, { t: 0 });
    eq('start files: a playlist without its init', (await two.s.startFiles(asked, verify)).get('360p')?.init, null);
    two.s.close();
  }
}

/** A provider driven by a script: when it answers (ms after asked) and with what. */
function provider(name: string, clock: Clock, log: string[], o: { deadlineMs?: number; after?: number; answer?: Uint8Array | null | 'throw' | 'never'; declines?: (w: FileWant) => boolean; aborted?: string[] }): FileProvider {
  return {
    name,
    deadlineMs: o.deadlineMs ?? 1_000,
    ...(o.declines ? { declines: o.declines } : {}),
    get: (w, verify, signal) => {
      log.push(`${name}@${clock.t}${w.lastChance ? ' last' : ''}`);
      signal.addEventListener('abort', () => o.aborted?.push(name));
      const answer = o.answer;
      if (answer === 'never') return new Promise<Uint8Array | null>((r) => signal.addEventListener('abort', () => r(null)));
      // No delay: an answer in the same turn, not at the clock's next step.
      return (o.after ? clock.sleep(o.after) : Promise.resolve()).then(() => {
        if (answer === 'throw') throw new Error('provider broke');
        const b = answer ?? null;
        // A provider runs the check too (decision record 0112 point 8); this one is careless on purpose when told to send bad bytes.
        return b !== null && (verify(b) || name.startsWith('liar')) ? b : null;
      });
    },
  };
}

async function tierChecks(): Promise<void> {
  const v = video('t');
  const seg = `${v.root}/${v.segShas[0]}.m4s`;
  const initPath = `${v.root}/${v.initSha}.mp4`;
  const ok = (b: Uint8Array): boolean => sha(b) === v.segShas[0];
  const okInit = (b: Uint8Array): boolean => sha(b) === v.initSha;
  const setup = (providers: FileProvider[], origins: string[], clock: Clock, asked: string[], http?: () => boolean) => {
    const env: SourcesEnv = {
      fetch: async (url) => {
        asked.push(`${url}@${clock.t}`);
        const name = url.slice(url.lastIndexOf('/') + 1);
        const b = v.bySha.get(name.slice(0, name.indexOf('.')));
        return b ? new Response(b.slice()) : new Response(null, { status: 404 });
      },
      now: clock.now,
      sleep: clock.sleep,
    };
    const src = new SessionSources(v.root, origins.map((url) => ({ url })), { providers, env, ...(http ? { http } : {}) });
    src.learnFiles(v.files, v.masterSha);
    const delivered: string[] = [];
    src.bind({ delivered: (x) => delivered.push(x) });
    return { src, delivered };
  };
  const settle = <T>(p: Promise<T>): { done: () => T | undefined; err: () => unknown } => {
    let r: T | undefined;
    let e: unknown;
    p.then((x) => (r = x), (x) => (e = x));
    return { done: () => r, err: () => e };
  };

  {
    // Order: the keep tier first; HTTP is not asked when it answers.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const { src, delivered } = setup([provider('keep:', c, log, { after: 100, answer: v.segs[0]! }), provider('file-channel:', c, log, {})], ['https://o.test'], c, asked);
    const r = settle(src.get(seg, ok));
    await c.advance(200);
    eq('tiers: the keep tier first', [r.done()?.source, log, asked], ['keep:', ['keep:@0'], []]);
    eq('tiers: a provider is no origin that delivered', delivered, []);
  }
  {
    // Null hands on at once; HTTP is the last tier; providers hear of what HTTP delivered.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const heard: string[] = [];
    const keep = { ...provider('keep:', c, log, { answer: null }), delivered: (w: FileWant, b: Uint8Array, from: string) => heard.push(`${w.role}:${sha(b) === w.sha256}:${from}`) };
    const { src, delivered } = setup([keep, provider('file-channel:', c, log, { answer: null })], ['https://o.test'], c, asked);
    const r = settle(src.get(initPath, okInit));
    await c.advance(1_000);
    eq('tiers: null hands on at once, to HTTP last', [r.done()?.source, log, asked], ['https://o.test', ['keep:@0', 'file-channel:@0'], [`https://o.test/${initPath}@0`]]);
    eq('tiers: providers hear what HTTP delivered, verified', heard, ['init:true:https://o.test']);
    eq('tiers: the origin that delivered is reported', delivered, ['https://o.test']);
  }
  {
    // A deadline: the next tier starts too; the first that verifies wins and stops the rest.
    const c = new Clock();
    const log: string[] = [];
    const aborted: string[] = [];
    const asked: string[] = [];
    const { src } = setup([provider('keep:', c, log, { deadlineMs: 500, answer: 'never', aborted }), provider('file-channel:', c, log, { deadlineMs: 2_000, after: 300, answer: v.segs[0]!, aborted })], ['https://o.test'], c, asked);
    const r = settle(src.get(seg, ok));
    await c.advance(1_000);
    eq('tiers: the next tier at the deadline, the slow one stopped', [r.done()?.source, log, aborted.includes('keep:'), asked], ['file-channel:', ['keep:@0', 'file-channel:@500'], true, []]);
  }
  {
    // HTTP after a keep tier's deadline is timed from the round's start, as a provider's answer is.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const { src } = setup([provider('keep:', c, log, { deadlineMs: 500, answer: 'never' })], ['https://o.test'], c, asked);
    const r = settle(src.get(seg, ok));
    await c.advance(1_000);
    const got = r.done();
    eq('tiers: HTTP after the keep deadline, timed from the round start', [got?.source, (got?.firstByteMs ?? 0) >= 500, (got?.totalMs ?? 0) >= 500], ['https://o.test', true, true]);
  }
  {
    // A provider that throws, or sends bytes that do not verify, counts as null.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const lines: string[] = [];
    const { src } = setup([provider('keep:', c, log, { answer: 'throw' }), provider('liar:', c, log, { answer: v.segs[1]! })], ['https://o.test'], c, asked);
    src.bind({ log: (m) => lines.push(m) });
    const r = settle(src.get(seg, ok));
    await c.advance(1_000);
    eq('tiers: a throw and bad bytes are null; HTTP delivers', [r.done()?.source, r.err(), asked.length], ['https://o.test', undefined, 1]);
    eq('tiers: and both are logged', [lines.some((l) => l.includes('keep:') && l.includes('provider broke')), lines.some((l) => l.includes('liar:') && l.includes('do not verify'))], [true, true]);
  }
  {
    // A provider may decline a role at once: the file channel declines segments.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const fc = provider('file-channel:', c, log, { answer: v.init, declines: (w) => w.role === 'segment' });
    const { src } = setup([fc], ['https://o.test'], c, asked);
    const a = settle(src.get(seg, ok));
    await c.advance(500);
    const b = settle(src.get(initPath, okInit));
    await c.advance(500);
    eq('tiers: a declined role is not asked; another role is', [a.done()?.source, b.done()?.source, log], ['https://o.test', 'file-channel:', ['file-channel:@500']]);
  }
  {
    // An empty HTTP set ends nothing at once: the last provider with a chance has no deadline.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const { src } = setup([provider('keep:', c, log, { answer: null }), provider('file-channel:', c, log, { deadlineMs: 1_000, after: 6_000, answer: v.init })], [], c, asked);
    const r = settle(src.get(initPath, okInit, undefined, true));
    await c.advance(5_000);
    eq('tiers: no origin: still waiting on the last provider past its deadline', [r.done(), r.err()], [undefined, undefined]);
    await c.advance(2_000);
    eq('tiers: no origin: the last provider delivers, told it is the last', [r.done()?.source, log], ['file-channel:', ['keep:@0', 'file-channel:@0 last']]);
  }
  {
    // Every tier failed: with `once` that is an error (after every tier); without, a wait and another round.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const { src } = setup([provider('keep:', c, log, { after: 200, answer: null })], [], c, asked);
    const once = settle(src.get(initPath, okInit, undefined, true));
    await c.advance(100);
    eq('tiers: once: not failed before every tier has answered', once.err(), undefined);
    await c.advance(200);
    eq('tiers: once: failed when every tier has', String(once.err()), `Error: every source failed ${initPath}`);
    let turn = 0;
    const later: FileProvider = {
      name: 'keep:',
      deadlineMs: 1_000,
      get: async () => (turn++ === 0 ? null : v.init),
    };
    const s2 = setup([later], [], c, asked);
    const r = settle(s2.src.get(initPath, okInit));
    await c.advance(ALL_FAILED_WAIT_MS - 500);
    eq('tiers: every tier failed: waiting, not failed', [r.done(), r.err(), turn], [undefined, undefined, 1]);
    await c.advance(1_000);
    eq('tiers: then every tier again', [r.done()?.source, turn], ['keep:', 2]);
    eq('tiers: timed from the request, the wait between rounds included', (r.done()?.firstByteMs ?? 0) >= ALL_FAILED_WAIT_MS, true);
  }
  {
    // An origin that rests after its strikes cannot be asked: the provider is told it is the last chance.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const { src } = setup([provider('file-channel:', c, log, { deadlineMs: 500, after: 2_000, answer: v.init })], ['https://o.test'], c, asked);
    for (let i = 0; i < 2; i++) src.set.outcome('https://o.test', { kind: 'error' }, c.t);
    const r = settle(src.get(initPath, okInit));
    await c.advance(3_000);
    eq('tiers: a resting origin leaves the provider the last chance', [r.done()?.source, log, asked], ['file-channel:', ['file-channel:@0 last'], []]);
  }
  {
    // An origin that rested while the providers were asked is asked in the same round, once its
    // rest is over, not only once the providers have answered.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    const { src } = setup([provider('file-channel:', c, log, { after: REST_MS + 1_000, answer: null })], ['https://o.test'], c, asked);
    for (let i = 0; i < 2; i++) src.set.outcome('https://o.test', { kind: 'error' }, c.t);
    const r = settle(src.get(initPath, okInit, undefined, true));
    await c.advance(REST_MS + 2_000);
    eq('tiers: an origin rested meanwhile is asked in the same round, when its rest is over', [r.done()?.source, asked], ['https://o.test', [`https://o.test/${initPath}@${REST_MS}`]]);
  }
  {
    // HTTP on, its only origin resting (NFX-17 §4.3): the file channel is the last with a chance
    // and waits with no deadline. When the rest is over, HTTP joins the round under way, and the
    // provider, still waiting, is not stopped before the origin delivers.
    const c = new Clock();
    const log: string[] = [];
    const aborted: string[] = [];
    const asked: string[] = [];
    const { src } = setup([provider('file-channel:', c, log, { deadlineMs: 4_000, answer: 'never', aborted })], ['https://o.test'], c, asked);
    for (let i = 0; i < 2; i++) src.set.outcome('https://o.test', { kind: 'error' }, c.t);
    const r = settle(src.get(initPath, okInit));
    await c.advance(REST_MS - 1_000);
    eq('tiers: the only origin resting: the file channel waits as the last chance, the origin asked nothing', [r.done(), asked, log, aborted], [undefined, [], ['file-channel:@0 last'], []]);
    await c.advance(2_000);
    eq('tiers: its rest over: HTTP joins the round under way and delivers', [r.done()?.source, asked, aborted], ['https://o.test', [`https://o.test/${initPath}@${REST_MS}`], ['file-channel:']]);
  }
  {
    // The same, switched to `peers-only` before the rest is over: still nothing asked of it.
    const c = new Clock();
    const asked: string[] = [];
    let http = true;
    const { src } = setup([provider('file-channel:', c, [], { deadlineMs: 4_000, answer: 'never' })], ['https://o.test'], c, asked, () => http);
    for (let i = 0; i < 2; i++) src.set.outcome('https://o.test', { kind: 'error' }, c.t);
    const r = settle(src.get(initPath, okInit));
    await c.advance(1_000);
    http = false;
    src.recheck();
    await c.advance(REST_MS + 5_000);
    eq('tiers: resting, then peers-only: the rest ends and the origin is still asked nothing', [r.done(), asked], [undefined, []]);
    http = true;
    src.recheck();
    await c.advance(500);
    eq('tiers: and HTTPS back: it is asked at once', [r.done()?.source, asked.length], ['https://o.test', 1]);
  }
  {
    // A switch to `peers-only` before HTTP's turn in a round (the file channel's deadline): when
    // its turn comes it asks nothing and is held back; the file channel goes on. HTTPS back on,
    // the fallback held back starts at once.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    let http = true;
    const { src } = setup([provider('file-channel:', c, log, { deadlineMs: 4_000, answer: 'never' })], ['https://o.test'], c, asked, () => http);
    const r = settle(src.get(initPath, okInit));
    await c.advance(1_000);
    http = false;
    src.recheck();
    await c.advance(5_000);
    eq('tiers: peers-only before HTTP\'s turn: held back, the origin asked nothing', [r.done(), asked, log], [undefined, [], ['file-channel:@0']]);
    http = true;
    src.recheck();
    await c.advance(500);
    eq('tiers: HTTPS back: the fallback held back starts at once', [r.done()?.source, asked], ['https://o.test', [`https://o.test/${initPath}@6000`]]);
  }
  {
    // An HTTP request under way at the switch to `peers-only` is let finish, but no second origin
    // joins it at the 2 s hedge (`fetchFile` asks `http()` before each new request).
    const c = new Clock();
    const asked: string[] = [];
    let http = true;
    const env: SourcesEnv = {
      fetch: async (url) => {
        asked.push(`${url.slice(0, url.indexOf(v.root) - 1)}@${c.t}`);
        if (url.startsWith('https://a.test')) await c.sleep(3_000);
        return new Response(v.init.slice());
      },
      now: c.now,
      sleep: c.sleep,
    };
    const src = new SessionSources(v.root, [{ url: 'https://a.test' }, { url: 'https://b.test' }], { providers: [provider('keep:', c, [], { answer: null })], env, http: () => http });
    src.learnFiles(v.files, v.masterSha);
    const r = settle(src.get(initPath, okInit));
    await c.advance(1_000);
    http = false;
    src.recheck();
    await c.advance(4_000);
    eq('tiers: peers-only while a request is under way: it finishes, no hedge to a second origin', [r.done()?.source, asked], ['https://a.test', ['https://a.test@0']]);
  }
  {
    // A provider's bytes of another size than the hash list gives are refused, though they hash
    // right (a list whose size and sha256 disagree): §6.10, `end` before the size is a mismatch.
    const c = new Clock();
    const asked: string[] = [];
    const lines: string[] = [];
    const env: SourcesEnv = { fetch: async () => new Response(null, { status: 404 }), now: c.now, sleep: c.sleep };
    const src = new SessionSources(v.root, [], { providers: [provider('file-channel:', c, [], { answer: v.init })], env });
    src.learnFiles(v.files.map((f) => (f.sha256 === v.initSha ? { ...f, size: v.init.byteLength + 1 } : f)), v.masterSha);
    src.bind({ log: (m) => lines.push(m) });
    const r = settle(src.get(initPath, okInit, undefined, true));
    await c.advance(500);
    eq('tiers: bytes shorter than the listed size: refused', [r.done(), String(r.err()).includes('every source failed'), lines.some((l) => l.includes('do not verify')), asked], [undefined, true, true, []]);
  }
  {
    // HTTP off (NFX-10 §7.3 `peers-only`): no origin is asked, in any round; the last provider
    // has no deadline. Switched back on, the origin may rescue the same file.
    const c = new Clock();
    const log: string[] = [];
    const asked: string[] = [];
    let http = false;
    let turn = 0;
    const fc: FileProvider = {
      name: 'file-channel:',
      deadlineMs: 500,
      get: async (w) => {
        log.push(`file-channel:@${c.t}${w.lastChance ? ' last' : ''}`);
        turn += 1;
        return null;
      },
    };
    const { src } = setup([fc], ['https://o.test'], c, asked, () => http);
    const r = settle(src.get(initPath, okInit));
    await c.advance(ALL_FAILED_WAIT_MS * 3 + 500);
    eq('tiers: HTTP off: the origin is never asked, round after round', [r.done(), asked, turn >= 3, log[0]], [undefined, [], true, 'file-channel:@0 last']);
    http = true;
    await c.advance(ALL_FAILED_WAIT_MS + 500);
    eq('tiers: HTTP back on: the origin rescues the same file', [r.done()?.source, asked.length], ['https://o.test', 1]);
  }
  {
    // HTTP off: a file no provider can be asked for is never fetched: a name the hash list lacks
    // is refused at once, a role the providers decline waits. HTTP on, the latter is fetched.
    const c = new Clock();
    const asked: string[] = [];
    const fc = provider('file-channel:', c, [], { answer: v.init, declines: (w) => w.role === 'segment' });
    const off = setup([fc], ['https://o.test'], c, asked, () => false);
    const unknown = settle(off.src.get(`${v.root}/${'0'.repeat(64)}.m4s`, ok, undefined, true));
    const declined = settle(off.src.get(seg, ok));
    await c.advance(ALL_FAILED_WAIT_MS * 2);
    eq('tiers: HTTP off, a name the list lacks: refused, nothing fetched', [unknown.done(), String(unknown.err()).includes('no file over HTTPS'), asked], [undefined, true, []]);
    eq('tiers: HTTP off, a declined role: waiting, nothing fetched', [declined.done(), declined.err(), asked], [undefined, undefined, []]);
    const on = setup([fc], ['https://o.test'], c, asked, () => true);
    const r2 = settle(on.src.get(seg, ok));
    await c.advance(1_000);
    eq('tiers: HTTP on, a declined role: fetched', [r2.done()?.source, asked.length], ['https://o.test', 1]);
  }
  {
    // Where a start-up file's bytes came from is where its first copy that verified came from
    // (NFX-10 §6.10 "Which levels": a rendition is the peers' once its playlist and init have
    // verified from a peer). A provider that keeps what HTTPS delivered answers it again under its
    // own name, and those bytes still came over HTTPS.
    const c = new Clock();
    const asked: string[] = [];
    let held: Uint8Array | null = null;
    const keeps: FileProvider = {
      name: 'file-channel:',
      deadlineMs: 500,
      get: async () => held,
      delivered: (_w, b) => {
        held = b;
      },
    };
    const { src } = setup([keeps], ['https://o.test'], c, asked);
    const one = settle(src.get(initPath, okInit));
    await c.advance(1_000);
    const two = settle(src.get(initPath, okInit));
    await c.advance(1_000);
    eq('tiers: HTTPS first, then the provider answers its copy', [one.done()?.source, two.done()?.source, asked.length], ['https://o.test', 'file-channel:', 1]);
    eq('tiers: those bytes came over HTTPS all the same', src.fromProvider(initPath), false);
    // A peer's bytes first: from a provider, whatever answers later. A file never fetched: not.
    const peer = setup([provider('file-channel:', c, [], { answer: v.init })], ['https://o.test'], c, []);
    const three = settle(peer.src.get(initPath, okInit));
    await c.advance(500);
    eq('tiers: a provider\'s bytes first: from a provider', [three.done()?.source, peer.src.fromProvider(initPath), peer.src.fromProvider(`${v.root}/${v.playlistSha}.m3u8`)], ['file-channel:', true, false]);
  }
  {
    // An abort stops every tier.
    const c = new Clock();
    const log: string[] = [];
    const aborted: string[] = [];
    const asked: string[] = [];
    const { src } = setup([provider('keep:', c, log, { answer: 'never', aborted })], [], c, asked);
    const ctl = new AbortController();
    const r = settle(src.get(initPath, okInit, ctl.signal));
    await c.advance(100);
    ctl.abort();
    await c.advance(100);
    eq('tiers: an abort rejects and stops the provider', [r.err() !== undefined, aborted], [true, ['keep:']]);
  }
  {
    // What providers are told: path, sha256, role, rendition, byte limit; a path the list does not name gets none.
    const c = new Clock();
    const { src } = setup([], [], c, []);
    src.learnPlaylist(new TextDecoder().decode(v.playlist), '360p');
    eq('tiers: a segment want', src.want(seg, undefined), { path: seg, root: v.root, sha256: v.segShas[0], role: 'segment', rendition: '360p', maxBytes: v.segs[0]!.byteLength, size: v.segs[0]!.byteLength, lastChance: false });
    eq('tiers: the hash list: no size, its limit alone', [src.want(v.root, 16)?.size, src.want(v.root, 16)?.maxBytes], [null, 16]);
    eq('tiers: the master by its fixed name', src.want(`${v.root}/master.m3u8`, undefined)?.sha256, v.masterSha);
    eq('tiers: the hash list by its root, the caller\'s limit', [src.want(v.root, 16)?.role, src.want(v.root, 16)?.maxBytes], ['hashlist', 16]);
    eq('tiers: a name the list lacks: no want', src.want(`${v.root}/${'0'.repeat(64)}.m4s`, undefined), null);
    eq('tiers: another root: no want', src.want(`${'1'.repeat(64)}/${v.segShas[0]}.m4s`, undefined), null);
  }
}

await storeChecks();
await sessionChecks();
await reviewChecks();
await stallChecks();
await tierChecks();
console.log(`keep: ${ran - bad}/${ran} passed`);
process.exit(bad === 0 ? 0 : 1);

/**
 * The file channel's requester side (NFX-10 §6.10): `FilePeer` over a stand-in channel pair,
 * and `FileChannelProvider`'s choosing of peers, against scripted servers that read with
 * ./src/file-channel.ts's `Channel` (so the page's side of the protocol is checked too).
 * The provider's 2 s / 4 s / 10 s waits run on a clock 100 times faster than the real one, or on
 * one the test steps.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */
import { createHash } from 'node:crypto';

import * as fc from './src/file-channel';
import { type DataChannelLike, FilePeer } from './src/file-peer';
import { Meter, fetchFile } from './src/fetcher';
import { FileChannelProvider, JOIN_AFTER_MS, STALL_MS, type WantLike } from './src/file-provider';
import { untilStartable } from './src/peer-start';
import { SessionSources } from './src/session-sources';
import { SourceSet } from './src/sources';

let bad = 0;
let ran = 0;
function eq(what: string, got: unknown, want: unknown): void {
  ran += 1;
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    bad += 1;
    console.error(`${what}: got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`);
  }
}
const sleep = (ms: number): Promise<void> => new Promise((r) => setTimeout(r, ms));
const sha = (b: Uint8Array): string => createHash('sha256').update(b).digest('hex');
const bytes = (n: number, seed: number): Uint8Array => Uint8Array.from({ length: n }, (_, i) => (i * 7 + seed) % 251);

// ---- a channel pair -------------------------------------------------------------------------
type L = (e: { data: unknown }) => void;
class End implements DataChannelLike {
  readonly label = fc.LABEL;
  readyState: string;
  binaryType = 'blob';
  other: End | null = null;
  readonly sent: Uint8Array[] = [];
  readonly #l = new Map<string, Set<(e: never) => void>>();
  constructor(state = 'open') {
    this.readyState = state;
  }
  send(data: Uint8Array): void {
    if (this.readyState !== 'open') throw new Error('not open');
    this.sent.push(data.slice());
    const peer = this.other!;
    const copy = data.slice().buffer;
    queueMicrotask(() => {
      if (peer.readyState === 'open') peer.fire('message', { data: copy });
    });
  }
  close(): void {
    if (this.readyState === 'closed') return;
    this.readyState = 'closed';
    this.fire('close');
    this.other?.close();
  }
  open(): void {
    this.readyState = 'open';
    this.fire('open');
  }
  fire(type: string, e?: unknown): void {
    for (const f of [...(this.#l.get(type) ?? [])]) (f as (e: unknown) => void)(e);
  }
  addEventListener(type: string, f: L | (() => void)): void {
    let s = this.#l.get(type);
    if (s === undefined) this.#l.set(type, (s = new Set()));
    s.add(f as never);
  }
  removeEventListener(type: string, f: L | (() => void)): void {
    this.#l.get(type)?.delete(f as never);
  }
}
function pair(state = 'open'): [End, End] {
  const a = new End(state);
  const b = new End(state);
  a.other = b;
  b.other = a;
  return [a, b];
}

// ---- a scripted server ----------------------------------------------------------------------
type Mode = 'serve' | 'missing' | 'busy' | 'silent' | 'corrupt' | 'oversize' | 'no-hello';
class Server {
  readonly book = new fc.Channel();
  gets = 0;
  lists = 0;
  open = 0;
  maxOpen = 0;
  cancels = 0;
  /** Of `cancels`, those of a `list`. */
  listCancels = 0;
  /** When the first `get` arrived (the clock `o.now`, or else `performance.now()`), or null. */
  firstGetAt: number | null = null;
  error: string | null = null;
  readonly #reqs = new Set<number>();
  readonly #lists = new Set<number>();
  constructor(
    readonly ch: End,
    readonly files: Map<string, Uint8Array>,
    readonly o: { mode?: Mode; have?: fc.Have; delayMs?: number; flags?: number; helloAfterMs?: number; now?: () => number } = {},
  ) {
    ch.binaryType = 'arraybuffer';
    ch.addEventListener('message', (e) => this.#read(new Uint8Array(e.data as ArrayBuffer)));
    const hello = (): void => {
      if (ch.readyState === 'open') ch.send(fc.encode({ t: 'hello', version: 1, flags: o.flags ?? fc.FLAG_FILES }));
    };
    if (o.mode !== 'no-hello') {
      if (o.helloAfterMs === undefined) hello();
      else setTimeout(hello, o.helloAfterMs);
    }
  }
  #read(m: Uint8Array): void {
    let r: fc.Read;
    try {
      r = this.book.read(m);
    } catch (e) {
      this.error = String(e);
      return;
    }
    if (r.t === 'cancelled') {
      this.cancels += 1;
      if (this.#lists.delete(r.req)) this.listCancels += 1;
      if (this.#reqs.delete(r.req)) this.open -= 1;
      return;
    }
    if (r.t !== 'request') return;
    if (r.asked.t === 'list') {
      this.lists += 1;
      this.#lists.add(r.req);
    } else {
      this.gets += 1;
      this.firstGetAt ??= this.o.now?.() ?? performance.now();
    }
    const { req, asked, admit } = r;
    this.open += 1;
    this.#reqs.add(req);
    this.maxOpen = Math.max(this.maxOpen, this.open);
    const answer = (msgs: Uint8Array[]): void => {
      // Cancelled meanwhile: nothing to answer.
      if (!this.#reqs.delete(req)) return;
      this.open -= 1;
      this.book.answered(req);
      for (const x of msgs) if (this.ch.readyState === 'open') this.ch.send(x);
    };
    const mode = this.o.mode ?? 'serve';
    if (mode === 'silent') return;
    setTimeout(() => {
      if (asked.t === 'list') return answer([fc.encode({ t: 'have', req, have: this.o.have ?? { whole: [], part: [] } })]);
      if (asked.t !== 'file') return answer([fc.encode({ t: 'missing', req })]);
      const f = this.files.get(asked.sha);
      if (mode === 'busy') return answer([fc.encode({ t: 'busy', req })]);
      if (mode === 'missing' || f === undefined || admit === 'missing') return answer([fc.encode({ t: 'missing', req })]);
      if (mode === 'corrupt') return answer(fc.dataMessages(req, f.map((x) => x ^ 1)));
      if (mode === 'oversize') return answer(fc.dataMessages(req, new Uint8Array(f.length + 1)));
      // Cancelled meanwhile: nothing goes, and nothing counts.
      if (!this.#reqs.has(req)) return;
      // Its first `data` goes: it counts toward the file's two sends (NFX-10 §6.10).
      this.book.begin(asked.sha);
      answer(fc.dataMessages(req, f));
    }, this.o.delayMs ?? 1);
  }
}

// ---- FilePeer -------------------------------------------------------------------------------
{
  const big = bytes(2 * fc.MAX_DATA + 100, 3);
  const small = bytes(50, 9);
  const files = new Map([
    [sha(big), big],
    [sha(small), small],
  ]);
  const [page, srv] = pair();
  const server = new Server(srv, files, { have: { whole: [1], part: [0] } });
  const p = new FilePeer('a'.repeat(64), page);
  eq('peer: our hello first, setting no bit', [...page.sent[0]!], [4, 1, 0]);
  eq('peer: ready with the server flags', await p.ready, fc.FLAG_FILES);
  const got = await p.get(sha(big), big.length);
  eq('peer: a file over three data messages', got.t === 'file' ? sha(got.bytes) : got.t, sha(big));
  eq('peer: missing', (await p.get('0'.repeat(64), 10)).t, 'missing');
  const have = await p.list('f'.repeat(64));
  eq('peer: have, by index', have.t === 'have' ? have.have : have.t, { whole: [1], part: [0] });
  // Nine at once: never more than eight open on the wire.
  server.maxOpen = 0;
  const nine = await Promise.all(Array.from({ length: 9 }, (_, i) => p.get(String(i).repeat(64), 10)));
  eq('peer: nine asked, all answered', nine.map((a) => a.t), Array(9).fill('missing'));
  eq('peer: at most eight open', server.maxOpen, fc.MAX_OPEN_REQUESTS);
  // Every request, `get` or `list`, takes a `req` never used on the channel (§6.10).
  const reqs = page.sent.map((m) => fc.decode(m)).flatMap((m) => (m.t === 'get' || m.t === 'list' ? [m.req] : []));
  eq('peer: every request takes a req never used before', [reqs.length >= 11, new Set(reqs).size === reqs.length], [true, true]);
  // One file asked twice at once: the second waits for the first (never two open for one file).
  const twice = await Promise.all([p.get(sha(small), 50), p.get(sha(small), 50)]);
  eq('peer: one file asked twice, answered twice', twice.map((a) => (a.t === 'file' ? sha(a.bytes) : a.t)), [sha(small), sha(small)]);
  eq('peer: the server saw no protocol error', server.error, null);
  p.close();
  eq('peer: closed after close', [p.closed, page.readyState], [true, 'closed']);
  eq('peer: a get after close', (await p.get(sha(small), 50)).t, 'closed');
}
{
  // A server that stops serving a file mid-answer (its revision withdrawn, NFX-02 §6) ends the
  // answer with `missing` after some `data` (NFX-10 §6.10: it "will not serve it"): the request
  // settles `missing`, the bytes that came are dropped, and the channel stays open for the rest.
  const [page, srv] = pair();
  const asked: fc.Message[] = [];
  srv.binaryType = 'arraybuffer';
  srv.addEventListener('message', (e) => asked.push(fc.decode(new Uint8Array(e.data as ArrayBuffer))));
  const why: string[] = [];
  const p = new FilePeer('e'.repeat(64), page, (w) => why.push(w));
  srv.send(fc.encode({ t: 'hello', version: 1, flags: fc.FLAG_FILES }));
  await p.ready;
  const f = bytes(3 * fc.MAX_DATA, 4);
  const pending = p.get(sha(f), f.length);
  await sleep(5);
  const get = asked.find((m): m is Extract<fc.Message, { t: 'get' }> => m.t === 'get');
  if (get === undefined) throw new Error('no get');
  srv.send(fc.dataMessages(get.req, f)[0]!);
  srv.send(fc.encode({ t: 'missing', req: get.req }));
  eq('peer: missing after some data: settles missing', (await pending).t, 'missing');
  eq('peer: no protocol error, the channel stays open', [p.closed, why, p.openRequests], [false, [], 0]);
  const small = bytes(20, 8);
  const next = p.get(sha(small), small.length);
  await sleep(5);
  const again = asked.filter((m): m is Extract<fc.Message, { t: 'get' }> => m.t === 'get')[1];
  if (again === undefined) throw new Error('no second get');
  for (const m of fc.dataMessages(again.req, small)) srv.send(m);
  const got = await next;
  eq('peer: and the next file comes whole', got.t === 'file' ? sha(got.bytes) : got.t, sha(small));
  p.close();
}
{
  // Cancel: a request whose signal aborts sends cancel and settles cancelled.
  const [page, srv] = pair();
  const server = new Server(srv, new Map(), { mode: 'silent' });
  const p = new FilePeer('b'.repeat(64), page);
  await p.ready;
  const ctl = new AbortController();
  const asked = p.get('2'.repeat(64), 10, ctl.signal);
  await sleep(5);
  ctl.abort();
  eq('peer: cancelled', (await asked).t, 'cancelled');
  await sleep(5);
  eq('peer: the server got cancel', [server.cancels, server.open, p.openRequests], [1, 0, 0]);
  // closeWhenIdle waits for the open request, then closes.
  const pending = p.get('3'.repeat(64), 10);
  await sleep(5);
  p.closeWhenIdle();
  eq('peer: still open with a request open', p.closed, false);
  eq('peer: no new request once told to close', (await p.get('4'.repeat(64), 10)).t, 'closed');
  srv.send(fc.encode({ t: 'missing', req: 2 }));
  eq('peer: the open request is answered', (await pending).t, 'missing');
  eq('peer: then closes', p.closed, true);
}
{
  // More bytes than asked for: a mismatch (§6.10 "Receiver duties"), not a plain close: the
  // request settles `mismatch` for the caller to drop the peer, and the channel closes.
  const f = bytes(100, 1);
  const [page, srv] = pair();
  new Server(srv, new Map([[sha(f), f]]), { mode: 'oversize' });
  const why: string[] = [];
  const p = new FilePeer('c'.repeat(64), page, (w) => why.push(w));
  await p.ready;
  eq('peer: more than maxBytes is a mismatch', (await p.get(sha(f), 100)).t, 'mismatch');
  eq('peer: the channel closes, told why', [p.closed, why], [true, ['more than 100 bytes for one file']]);
}
{
  // The request budget (§6.10): 30 at once, then 10 a second, per connection; past it the
  // channel closes. Every request counts, one answered `missing` too.
  const b = new fc.RequestBudget();
  const burst = Array.from({ length: fc.REQUEST_BURST }, () => b.take(1_000)).every((x) => x);
  eq('budget: a burst of 30, then none', [burst, b.take(1_000)], [true, false]);
  eq('budget: 10 a second after', [b.take(1_100), b.take(1_100), b.take(1_200)], [true, false, true]);
  eq('budget: never more than the burst saved', (() => {
    const c = new fc.RequestBudget();
    c.take(0);
    let n = 0;
    while (c.take(1_000_000)) n += 1;
    return n;
  })(), fc.REQUEST_BURST);
  // A page asked 31 times at once closes the channel at the 31st, and answers the 30 `missing`.
  // The budget's clock stands still across both bursts, so however long the host pauses between
  // them, nothing is earned back: the refill is the checks' above, on times they name.
  const [page, peerEnd] = pair();
  const why: string[] = [];
  const p = new FilePeer('d'.repeat(64), page, (w) => why.push(w), fc.HELLO_TIMEOUT_MS, () => 5_000);
  const answers: fc.Message[] = [];
  peerEnd.addEventListener('message', (e) => answers.push(fc.decode(new Uint8Array(e.data as ArrayBuffer))));
  peerEnd.send(fc.encode({ t: 'hello', version: 1, flags: 0 }));
  await p.ready.catch(() => 0);
  for (let req = 1; req <= fc.REQUEST_BURST; req++) peerEnd.send(fc.encode({ t: 'get', req, sha: String(req % 10).repeat(64) }));
  await sleep(5);
  eq('budget: 30 at once, each answered missing', [answers.filter((m) => m.t === 'missing').length, p.closed], [fc.REQUEST_BURST, false]);
  // Then past it: the 31st closes the channel, and the two after it are never read.
  for (let req = fc.REQUEST_BURST + 1; req <= fc.REQUEST_BURST + 3; req++) peerEnd.send(fc.encode({ t: 'get', req, sha: '9'.repeat(64) }));
  await sleep(5);
  const missing = answers.filter((m) => m.t === 'missing').length;
  eq('budget: past it, the channel closes', [missing, p.closed, why.length === 1 && why[0]!.includes('request budget')], [fc.REQUEST_BURST, true, true]);
}
{
  // A `beacons` answer whose event is not an event (here `created_at` below zero) is refused.
  const ev = { id: 'a'.repeat(64), pubkey: 'b'.repeat(64), created_at: -1, kind: 20464, tags: [], content: '', sig: 'c'.repeat(128) };
  let threw = false;
  try {
    fc.beaconsAnswer([ev as never]);
  } catch {
    threw = true;
  }
  eq('beacons: an event with a negative created_at is refused', threw, true);
}
{
  // Sparse tag arrays are refused before anything is written (`every` would skip an empty slot,
  // and `JSON.stringify` would write it as null, which the reader refuses): in a tag, or in the
  // tag list. Empty arrays and arrays of strings still go, and read back.
  const ev = (tags: unknown) => ({ id: 'a'.repeat(64), pubkey: 'b'.repeat(64), created_at: 1, kind: 20464, tags, content: '', sig: 'c'.repeat(128) });
  const refused = (e: unknown): boolean => {
    try {
      fc.beaconsAnswer([e as never]);
      return false;
    } catch {
      return true;
    }
  };
  const holeAfter = ['e'];
  holeAfter.length = 2;
  eq('beacons: a sparse tag is refused', [refused(ev([new Array(1)])), refused(ev([holeAfter]))], [true, true]);
  eq('beacons: a sparse tag list is refused', refused(ev(new Array(1))), true);
  eq('beacons: empty tags, an empty tag, a tag of strings still go', [refused(ev([])), refused(ev([[]])), refused(ev([['e', 'x']]))], [false, false, false]);
  eq('beacons: and read back', fc.readBeaconsAnswer(fc.beaconsAnswer([ev([['e', 'x'], []]) as never]))[0]?.tags, [['e', 'x'], []]);
}
{
  // No hello: ready rejects, the channel closes.
  const [page, srv] = pair();
  new Server(srv, new Map(), { mode: 'no-hello' });
  const why: string[] = [];
  const p = new FilePeer('d'.repeat(64), page, (w) => why.push(w), 30);
  let rejected = false;
  await p.ready.catch(() => {
    rejected = true;
  });
  eq('peer: no hello in time', [rejected, p.closed, why], [true, true, ['no hello within 3 s']]);
}
{
  // A channel still connecting: hello goes when it opens. A peer that asks us is answered missing.
  const [page, srv] = pair('connecting');
  const p = new FilePeer('e'.repeat(64), page);
  eq('peer: nothing sent while connecting', page.sent.length, 0);
  page.open();
  srv.open();
  srv.binaryType = 'arraybuffer';
  const answers: number[][] = [];
  srv.addEventListener('message', (e) => answers.push([...new Uint8Array(e.data as ArrayBuffer)]));
  srv.send(fc.encode({ t: 'hello', version: 1, flags: 0 }));
  await p.ready;
  srv.send(fc.encode({ t: 'get', req: 7, sha: '5'.repeat(64) }));
  await sleep(5);
  eq('peer: hello on open, then missing for what it is asked', answers, [[4, 1, 0], [3, 7, 0, 0, 0]]);
  p.close();
}

// ---- FileChannelProvider --------------------------------------------------------------------
const FAST = 100;
const clockAt = (times: number) => ({
  now: () => performance.now() * times,
  sleep: (ms: number, signal: AbortSignal) =>
    new Promise<void>((resolve) => {
      if (signal.aborted) return resolve();
      const t = setTimeout(done, ms / times);
      function done(): void {
        clearTimeout(t);
        signal.removeEventListener('abort', done);
        resolve();
      }
      signal.addEventListener('abort', done, { once: true });
    }),
});
const fast = clockAt(FAST);
/**
 * A clock the test steps (`to`): `now` is the time it was stepped to, and a `sleep` ends when the
 * clock is stepped to its end, or at once when it aborts. Waits due by then end in the order they
 * fall due, each at its own time, with real time between them for what it starts (the channels'
 * messages): no host's scheduling moves the times the provider sees.
 */
const stepped = () => {
  let t = 0;
  const waits: { at: number; end: () => void }[] = [];
  return {
    now: () => t,
    sleep: (ms: number, signal: AbortSignal) =>
      new Promise<void>((resolve) => {
        if (signal.aborted) return resolve();
        const w = { at: t + ms, end };
        function end(): void {
          const i = waits.indexOf(w);
          if (i >= 0) waits.splice(i, 1);
          signal.removeEventListener('abort', end);
          resolve();
        }
        waits.push(w);
        signal.addEventListener('abort', end, { once: true });
      }),
    async to(when: number): Promise<void> {
      for (;;) {
        const due = waits.filter((w) => w.at <= when).sort((a, b) => a.at - b.at)[0];
        if (due === undefined) break;
        t = due.at;
        due.end();
        await sleep(5);
      }
      t = when;
      await sleep(5);
    },
  };
};
/** Real time until `ok`, or an error after `ms`. */
async function until(what: string, ok: () => boolean, ms = 10_000): Promise<void> {
  const end = performance.now() + ms;
  while (!ok()) {
    if (performance.now() > end) throw new Error(`never: ${what}`);
    await sleep(2);
  }
}
const list = bytes(3000, 5);
const root = sha(list);
const init = bytes(400, 6);
const want = (s: string, role = 'init', lastChance = false, rendition: string | null = '720p'): WantLike => ({
  path: `${root}/${s}.mp4`,
  sha256: s,
  role,
  rendition,
  maxBytes: 1 << 20,
  lastChance,
});
const checks = (s: string) => (b: Uint8Array) => sha(b) === s;
const serverFor = (prov: FileChannelProvider, key: string, files: Map<string, Uint8Array>, o: ConstructorParameters<typeof Server>[2] = {}, room: 'stream' | 'video' = 'stream'): Server => {
  const [page, srv] = pair();
  const s = new Server(srv, files, o);
  prov.add(key, page, room);
  return s;
};
const all = new Map([
  [root, list],
  [sha(init), init],
]);
{
  const prov = new FileChannelProvider({ root, ...fast });
  const s1 = serverFor(prov, 'k1', all, { have: { whole: [1], part: [] } });
  await sleep(5);
  const got = await prov.get(want(root, 'hashlist', false, null), checks(root), new AbortController().signal);
  eq('provider: the hash list', got === null ? null : sha(got), root);
  eq('provider: its stats', [prov.stats.files, prov.stats.bytes, prov.ready], [1, list.length, 1]);
  await prov.haveFromAll(1000, new AbortController().signal);
  eq('provider: no levels before the hash list names the indices', prov.levels(['1080p', '720p']), { whole: [], part: [] });
  prov.learnHashList(['1080p', '720p'], new Map());
  eq('provider: levels from have (whole)', prov.levels(['1080p', '720p']), { whole: ['720p'], part: [] });
  eq('provider: only allowed renditions count', prov.levels(['1080p']), { whole: [], part: [] });
  // The cache answers a second ask with no request.
  const before = s1.gets;
  const again = await prov.get(want(root, 'hashlist', false, null), checks(root), new AbortController().signal);
  eq('provider: kept for the session', [again === null ? null : sha(again), s1.gets - before], [root, 0]);
  eq('provider: declines segments', await prov.get(want(sha(init), 'segment'), checks(sha(init)), new AbortController().signal), null);
  prov.destroy();
}
{
  // missing → the next peer; bytes that do not verify drop the peer for the session.
  const dropped: string[] = [];
  const prov = new FileChannelProvider({ root, ...fast, random: () => 0.5, onMismatch: (k) => dropped.push(k) });
  serverFor(prov, 'liar', all, { mode: 'corrupt' });
  serverFor(prov, 'empty', all, { mode: 'missing' });
  serverFor(prov, 'good', all, { delayMs: 20 });
  await sleep(5);
  const got = await prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal);
  eq('provider: the good peer delivers', got === null ? null : sha(got), sha(init));
  eq('provider: the liar is dropped', [dropped, prov.has('liar'), prov.ready], [['liar'], false, 2]);
  prov.destroy();
}
{
  // A peer that sends nothing: another joins after 2 s, before the 4 s it would be given up
  // after. On a clock the test steps: the second peer is ready before the join is due, and the
  // time checked is when it is asked, not when its bytes arrive.
  const clock = stepped();
  const prov = new FileChannelProvider({ root, now: clock.now, sleep: clock.sleep, random: () => 0 });
  const quiet = serverFor(prov, 'quiet', all, { mode: 'silent' });
  await until('the quiet peer is ready', () => prov.ready === 1);
  const p = prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal);
  await until('the quiet peer is asked', () => quiet.gets === 1);
  const late = serverFor(prov, 'late', all, { now: clock.now });
  await until('the late peer is ready', () => prov.ready === 2);
  await clock.to(JOIN_AFTER_MS - 1);
  const before = late.gets;
  // Short of the 4 s mark: a join only then would not have come yet. Then on, so it settles.
  await clock.to(STALL_MS - 1);
  const joinedAt = late.firstGetAt;
  await clock.to(3 * STALL_MS);
  const got = await Promise.race([p, sleep(10_000).then(() => 'never settled')]);
  eq('provider: a second peer joins the stalled request', got instanceof Uint8Array ? sha(got) : got, sha(init));
  eq('provider: after about 2 s, not 4', [before, joinedAt], [0, JOIN_AFTER_MS]);
  await until('the cancel arrives', () => quiet.cancels - quiet.listCancels > 0, 2_000).catch(() => {});
  eq('provider: the stalled request is cancelled', quiet.cancels - quiet.listCancels, 1);
  prov.destroy();
}
{
  // A `get` queued behind a long transfer on the same channel is waiting, not stalled (NFX-10
  // §6.10): the peer's bytes of the file asked before it keep it, though none of its own come
  // for about 6 s. An in-order server, one file at a time, a `data` message every 1.5 s.
  const SLOWER = 10;
  const prov = new FileChannelProvider({ root, ...clockAt(SLOWER), random: () => 0 });
  const [page, srv] = pair();
  srv.binaryType = 'arraybuffer';
  const book = new fc.Channel();
  const long = bytes(3 * fc.MAX_DATA, 11);
  const files = new Map([
    [sha(long), long],
    [sha(init), init],
  ]);
  const queue: number[] = [];
  const asked = new Map<number, string>();
  let cancels = 0;
  let sending = false;
  // When the file asked second gets its first byte.
  let secondFirstByte = 0;
  const pump = async (): Promise<void> => {
    if (sending) return;
    sending = true;
    for (let req = queue.shift(); req !== undefined; req = queue.shift()) {
      const f = files.get(asked.get(req) ?? '');
      if (f === undefined) continue;
      book.begin(asked.get(req) ?? '');
      for (const m of fc.dataMessages(req, f)) {
        if (!asked.has(req)) break;
        if (f === init && secondFirstByte === 0) secondFirstByte = performance.now();
        srv.send(m);
        await sleep(1500 / SLOWER);
      }
      book.answered(req);
    }
    sending = false;
  };
  srv.addEventListener('message', (e) => {
    const r = book.read(new Uint8Array(e.data as ArrayBuffer));
    if (r.t === 'cancelled') {
      cancels += 1;
      asked.delete(r.req);
    } else if (r.t === 'request' && r.asked.t === 'file') {
      asked.set(r.req, r.asked.sha);
      queue.push(r.req);
      void pump();
    }
  });
  srv.send(fc.encode({ t: 'hello', version: 1, flags: fc.FLAG_FILES }));
  prov.add('one', page, 'stream');
  await sleep(5);
  const t0 = performance.now();
  const first = prov.get(want(sha(long)), checks(sha(long)), new AbortController().signal);
  const second = prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal);
  const [a, b] = await Promise.all([first, second]);
  const firstByteMs = (secondFirstByte - t0) * SLOWER;
  eq('provider: the file asked first', a === null ? null : sha(a), sha(long));
  eq('provider: the one queued behind it, never given up on', [b === null ? null : sha(b), cancels], [sha(init), 0]);
  eq('provider: it waited past 4 s for its first byte', secondFirstByte > 0 && firstByteMs >= 4500, true);
  prov.destroy();
}
{
  // The server's count of a file's sends starts at its first `data`: a `get` cancelled before
  // its turn costs nothing, and only a file sent twice is then `missing`.
  const ch = new fc.Channel();
  ch.read(fc.encode({ t: 'hello', version: 1, flags: 0 }));
  const ask = (req: number): string => {
    const r = ch.read(fc.encode({ t: 'get', req, sha: 'ab'.repeat(32) }));
    return r.t === 'request' ? r.admit : r.t;
  };
  const admits: string[] = [];
  for (const req of [1, 2, 3]) {
    admits.push(ask(req));
    ch.read(fc.encode({ t: 'cancel', req }));
  }
  for (const req of [4, 5]) {
    admits.push(ask(req));
    ch.begin('ab'.repeat(32));
    ch.answered(req);
  }
  admits.push(ask(6));
  eq('channel: cancelled before its turn, three times, then sent twice, then missing', admits, ['serve', 'serve', 'serve', 'serve', 'serve', 'missing']);
}
{
  // A file the peer has sent twice on a channel: it answers `missing` there from then on, so the
  // requester asks that peer for it no more on this channel (NFX-10 §6.10).
  const small = bytes(70, 13);
  const [page, srv] = pair();
  new Server(srv, new Map([[sha(small), small]]));
  const p = new FilePeer('b'.repeat(64), page);
  await p.ready;
  const got: string[] = [];
  for (let i = 0; i < 3; i++) got.push((await p.get(sha(small), 1000)).t);
  eq('peer: a file sent twice, then missing; the requester knows', [got, p.sentTwice(sha(small)), p.sentTwice(root)], [['file', 'file', 'missing'], true, false]);
  p.close();
}
{
  // A `data` that crosses our `cancel` still counts toward the file's two sends, as the server
  // counts it once its first `data` is written (NFX-10 §6.10).
  const small = bytes(60, 17);
  const [page, srv] = pair();
  srv.binaryType = 'arraybuffer';
  const gets: number[] = [];
  srv.addEventListener('message', (e) => {
    const m = fc.decode(new Uint8Array(e.data as ArrayBuffer));
    if (m.t === 'get') gets.push(m.req);
  });
  srv.send(fc.encode({ t: 'hello', version: 1, flags: fc.FLAG_FILES }));
  const p = new FilePeer('c'.repeat(64), page);
  await p.ready;
  const answers: string[] = [];
  for (let i = 0; i < 2; i++) {
    const ctl = new AbortController();
    const a = p.get(sha(small), 1000, ctl.signal);
    await sleep(5);
    ctl.abort();
    for (const m of fc.dataMessages(gets[i] ?? -1, small)) srv.send(m);
    answers.push((await a).t);
    await sleep(5);
  }
  eq('peer: data that crossed our cancel counts toward the two sends', [answers, p.sentTwice(sha(small))], [['cancelled', 'cancelled'], true]);
  p.close();
}
{
  // No peer: a tier that is not the last hands on after the first-peer wait; the last one waits.
  const prov = new FileChannelProvider({ root, ...fast, firstPeerWaitMs: 2000 });
  const t0 = performance.now();
  eq('provider: no peer, not the last tier', await prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal), null);
  eq('provider: after the first-peer wait', (performance.now() - t0) * FAST >= 1500, true);
  eq('provider: then at once', await prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal), null);
  const asked = prov.get(want(sha(init), 'init', true), checks(sha(init)), new AbortController().signal);
  await sleep(10);
  eq('provider: the last tier wants it', prov.wanting, true);
  serverFor(prov, 'k', all);
  const got = await asked;
  eq('provider: the last tier waits for a peer', got === null ? null : sha(got), sha(init));
  eq('provider: and wants nothing after', prov.wanting, false);
  prov.destroy();
}
{
  // part only when no peer names a rendition whole; a have that lies is ignored after missing.
  const prov = new FileChannelProvider({ root, ...fast, random: () => 0 });
  serverFor(prov, 'p', new Map(), { have: { whole: [], part: [1] } });
  serverFor(prov, 'q', all, { have: { whole: [], part: [0] } });
  serverFor(prov, 'r', new Map(), { have: { whole: [2, 7], part: [] } });
  await sleep(5);
  await prov.haveFromAll(1000, new AbortController().signal);
  prov.learnHashList(['360p', '480p', '720p'], new Map());
  eq('provider: levels from part (a have past the list is ignored)', prov.levels(['360p', '480p', '720p']), { whole: [], part: ['360p', '480p'] });
  const got = await prov.get(want(sha(init), 'init', false, '480p'), checks(sha(init)), new AbortController().signal);
  eq('provider: p named 480p but has nothing; q delivers', got === null ? null : sha(got), sha(init));
  eq('provider: p has its have ignored', prov.levels(['360p', '480p', '720p']), { whole: [], part: ['360p'] });
  prov.destroy();
}
{
  // A `missing` from the two-send limit keeps the peer's `have`: two `get`s cancelled while their
  // first `data` was on its way, then a third, asked before that `data` came, answered `missing`.
  const prov = new FileChannelProvider({ root, ...fast });
  const [page, srv] = pair();
  srv.binaryType = 'arraybuffer';
  const gets: number[] = [];
  srv.addEventListener('message', (e) => {
    const m = fc.decode(new Uint8Array(e.data as ArrayBuffer));
    if (m.t === 'list') srv.send(fc.encode({ t: 'have', req: m.req, have: { whole: [], part: [1] } }));
    if (m.t !== 'get') return;
    gets.push(m.req);
    if (gets.length < 3) return;
    for (const r of gets.slice(0, 2)) for (const x of fc.dataMessages(r, init)) srv.send(x);
    srv.send(fc.encode({ t: 'missing', req: m.req }));
  });
  srv.send(fc.encode({ t: 'hello', version: 1, flags: fc.FLAG_FILES }));
  prov.add('x', page, 'stream');
  await sleep(5);
  await prov.haveFromAll(1000, new AbortController().signal);
  prov.learnHashList(['360p', '480p', '720p'], new Map());
  for (let i = 0; i < 2; i++) {
    const ctl = new AbortController();
    const a = prov.get(want(sha(init), 'init', false, '480p'), checks(sha(init)), ctl.signal);
    await sleep(5);
    ctl.abort();
    await a;
  }
  const got = await prov.get(want(sha(init), 'init', false, '480p'), checks(sha(init)), new AbortController().signal);
  eq('provider: a missing from the two-send limit keeps the have', [got, gets.length, prov.levels(['360p', '480p', '720p'])], [null, 3, { whole: [], part: ['480p'] }]);
  prov.destroy();
}
{
  // A stream-room channel replaces a video-room one, which closes once idle; the sweep closes
  // a video-room channel idle for 30 s.
  const prov = new FileChannelProvider({ root, ...fast });
  const [vpage, vsrv] = pair();
  new Server(vsrv, all);
  prov.add('k', vpage, 'video');
  await sleep(5);
  const [spage, ssrv] = pair();
  new Server(ssrv, all);
  prov.add('k', spage, 'stream');
  await sleep(5);
  eq('provider: the video-room channel closed, the stream one held', [vpage.readyState, spage.readyState, prov.has('k')], ['closed', 'open', true]);
  const [xpage, xsrv] = pair();
  new Server(xsrv, all);
  prov.add('k', xpage, 'video');
  eq('provider: a second channel to a held stream peer is closed', xpage.readyState, 'closed');
  const [ipage, isrv] = pair();
  new Server(isrv, all);
  prov.add('idle', ipage, 'video');
  await sleep(5);
  prov.sweep();
  eq('provider: a fresh video-room channel survives the sweep', ipage.readyState, 'open');
  const realNow = Date.now;
  Date.now = () => realNow() + 31_000;
  try {
    prov.sweep();
  } finally {
    Date.now = realNow;
  }
  eq('provider: an idle one does not', [ipage.readyState, prov.has('idle'), spage.readyState], ['closed', false, 'open']);
  prov.destroy();
  eq('provider: destroy closes every channel', spage.readyState, 'closed');
}
{
  // A video-room peer that sends its `hello` but never answers `list`: the `list` is given up on
  // after 4 s with no byte (cancelled), so no request holds its channel open; the channel still
  // serves files, and once idle for 30 s the sweep closes it, and the peer may be offered again.
  const prov = new FileChannelProvider({ root, ...fast });
  const [page, srv] = pair();
  srv.binaryType = 'arraybuffer';
  const book = new fc.Channel();
  let cancels = 0;
  let lists = 0;
  srv.addEventListener('message', (e) => {
    const r = book.read(new Uint8Array(e.data as ArrayBuffer));
    if (r.t === 'cancelled') cancels += 1;
    else if (r.t === 'request' && r.asked.t === 'list') lists += 1;
    else if (r.t === 'request' && r.asked.t === 'file') {
      const f = all.get(r.asked.sha);
      book.begin(r.asked.sha);
      book.answered(r.req);
      for (const m of f === undefined ? [fc.encode({ t: 'missing', req: r.req })] : fc.dataMessages(r.req, f)) srv.send(m);
    }
  });
  srv.send(fc.encode({ t: 'hello', version: 1, flags: fc.FLAG_FILES }));
  prov.add('mute', page, 'video');
  await sleep(5);
  const t0 = performance.now();
  await prov.haveFromAll(10_000, new AbortController().signal);
  const fakeMs = (performance.now() - t0) * FAST;
  eq('provider: an unanswered list is given up on after 4 s', [lists, cancels, fakeMs >= 3000 && fakeMs < 8000, prov.has('mute')], [1, 1, true, true]);
  const got = await prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal);
  eq('provider: its channel still serves files', got === null ? null : sha(got), sha(init));
  const realNow = Date.now;
  Date.now = () => realNow() + 31_000;
  try {
    prov.sweep();
  } finally {
    Date.now = realNow;
  }
  eq('provider: idle, no request open: the sweep closes it, and it may be offered again', [page.readyState, prov.has('mute')], ['closed', false]);
  prov.destroy();
}
{
  // A `have` counts while its peer is connected. Once its idle video-room channel has closed, a
  // re-pick looks for peers first (`repick` in ./src/lib.ts): it wants files, so the video room
  // offers to more of its members, and the same peer, reached again, names its renditions again
  // (§6.10 "Which levels").
  let more = 0;
  const prov = new FileChannelProvider({ root, ...fast, morePeers: () => (more += 1) });
  serverFor(prov, 'b', all, { have: { whole: [], part: [1] } }, 'video');
  await sleep(5);
  await prov.haveFromAll(1000, new AbortController().signal);
  prov.learnHashList(['720p', '480p'], new Map());
  eq('provider: a video-room peer names 480p in part', prov.levels(['720p', '480p']), { whole: [], part: ['480p'] });
  const realNow = Date.now;
  Date.now = () => realNow() + 31_000;
  try {
    prov.sweep();
  } finally {
    Date.now = realNow;
  }
  eq('provider: its idle channel closed, its have no longer counts', [prov.has('b'), prov.levels(['720p', '480p'])], [false, { whole: [], part: [] }]);
  const looking = prov.lookForPeers(10_000, new AbortController().signal);
  await sleep(1);
  eq('provider: a re-pick wants files and offers to more of the video room', [prov.wanting, more], [true, 1]);
  serverFor(prov, 'b', all, { have: { whole: [], part: [1] } }, 'video');
  await looking;
  await prov.haveFromAll(1000, new AbortController().signal);
  eq('provider: reached again, the peer names 480p again', prov.levels(['720p', '480p']), { whole: [], part: ['480p'] });
  prov.destroy();
}

{
  // A stream-room channel whose peer serves nothing there (§6.9: a node serving that
  // <namespace>:<video-id> for two creators): asked nothing and not held, so the video room
  // offers to that peer; a video-room channel with it then replaces the silent one.
  const prov = new FileChannelProvider({ root, ...fast });
  const [spage, ssrv] = pair();
  const silent = new Server(ssrv, all, { flags: 0 });
  prov.add('n', spage, 'stream');
  eq('provider: a channel whose hello has not come counts as held', prov.has('n'), true);
  await sleep(5);
  eq('provider: a silent stream-room channel is asked nothing and not held', [silent.lists, silent.gets, prov.has('n'), prov.ready], [0, 0, false, 0]);
  const [vpage, vsrv] = pair();
  const served = new Server(vsrv, all, { have: { whole: [0], part: [] } });
  prov.add('n', vpage, 'video');
  await sleep(5);
  eq('provider: a video-room channel replaces it', [spage.readyState, vpage.readyState, prov.has('n'), prov.ready, served.lists], ['closed', 'open', true, 1, 1]);
  const got = await prov.get(want(root, 'hashlist', false, null), checks(root), new AbortController().signal);
  eq('provider: and serves', got === null ? null : sha(got), root);
  prov.destroy();
}
{
  // The other way round: a stream-room channel serving nothing (flags 0) displaces no serving
  // video-room channel. It is closed; the video-room one keeps its `have`, and serves.
  const prov = new FileChannelProvider({ root, ...fast });
  const [vpage, vsrv] = pair();
  const video = new Server(vsrv, all, { have: { whole: [1], part: [] } });
  prov.add('v', vpage, 'video');
  await sleep(5);
  await prov.haveFromAll(1000, new AbortController().signal);
  prov.learnHashList(['720p', '480p'], new Map());
  const [spage, ssrv] = pair();
  new Server(ssrv, all, { flags: 0 });
  prov.add('v', spage, 'stream');
  await sleep(5);
  eq('provider: a stream-room channel serving nothing displaces no serving video-room one', [spage.readyState, vpage.readyState, prov.has('v'), prov.ready, prov.levels(['720p', '480p'])], ['closed', 'open', true, 1, { whole: ['480p'], part: [] }]);
  const got = await prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal);
  eq('provider: the video-room one still serves', [got === null ? null : sha(got), video.gets], [sha(init), 1]);
  prov.destroy();
}
{
  // A stream-room channel whose `hello` has not come yet: the video-room one goes on serving;
  // once that `hello` says it serves, the stream-room one takes over, and the idle video-room one
  // closes.
  const prov = new FileChannelProvider({ root, ...fast });
  const [vpage, vsrv] = pair();
  const video = new Server(vsrv, all, { have: { whole: [1], part: [] } });
  prov.add('w', vpage, 'video');
  await sleep(5);
  const [spage, ssrv] = pair();
  const stream = new Server(ssrv, all, { have: { whole: [0], part: [] }, helloAfterMs: 150 });
  prov.add('w', spage, 'stream');
  await sleep(5);
  const got = await prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal);
  eq('provider: the stream-room hello not come: the video-room one still serves', [got === null ? null : sha(got), video.gets, stream.gets, vpage.readyState, spage.readyState, prov.has('w')], [sha(init), 1, 0, 'open', 'open', true]);
  await sleep(200);
  eq('provider: its hello serves: it takes over, the idle video-room one closes', [vpage.readyState, spage.readyState, prov.has('w'), prov.ready, stream.lists], ['closed', 'open', true, 1, 1]);
  prov.destroy();
}
{
  // No video room (a bare root) and no peer ready: a start-up file the provider holds (HTTPS
  // delivered it, `delivered`) is not declined but answered at once; one it does not hold, and
  // every segment, still are.
  const prov = new FileChannelProvider({ root, ...fast, findsPeers: false });
  const w = want(sha(init));
  eq('provider: no peer, no video room, nothing held: declined', prov.declines(w), true);
  prov.delivered(w, init);
  const t0 = performance.now();
  const got = await prov.get(w, checks(sha(init)), new AbortController().signal);
  eq('provider: no peer, held: answered at once', [prov.declines(w), got === null ? null : sha(got), performance.now() - t0 < 50], [false, sha(init), true]);
  eq('provider: a segment, or a file not held: still declined', [prov.declines(want(sha(init), 'segment')), prov.declines(want('9'.repeat(64)))], [true, true]);
  prov.destroy();
}
{
  // An `end` before the size the hash list gives is a mismatch (§6.10 "Receiver duties"), though
  // the bytes hash to the listed sha256: the peer is dropped, the session told.
  const dropped: string[] = [];
  const short = bytes(99, 31);
  const prov = new FileChannelProvider({ root, ...fast, onMismatch: (k) => dropped.push(k) });
  serverFor(prov, 'short', new Map([[sha(short), short]]));
  await sleep(5);
  const got = await prov.get({ ...want(sha(short)), maxBytes: 100, size: 100 }, checks(sha(short)), new AbortController().signal);
  eq('provider: an end before the listed size is a mismatch: dropped, told', [got, dropped, prov.has('short')], [null, ['short'], false]);
  prov.destroy();
  // The hash list has no listed size: its limit alone bounds it, and a shorter one is taken.
  const prov2 = new FileChannelProvider({ root, ...fast });
  serverFor(prov2, 'list', all);
  await sleep(5);
  const hl = await prov2.get({ ...want(root, 'hashlist', false, null), maxBytes: list.length + 1000, size: null }, checks(root), new AbortController().signal);
  eq('provider: the hash list, under its limit, no size listed: taken', hl === null ? null : sha(hl), root);
  prov2.destroy();
}
{
  // A start-up file whose copy came over HTTPS (another tier, `delivered`) answers for playback
  // with no peer asked, but confirms nothing of the peers: `confirm` asks a peer for it, and only
  // a peer's transfer counts. Once one has, it is not asked again (§6.10 "Which levels").
  const prov = new FileChannelProvider({ root, ...fast });
  const s = serverFor(prov, 'c', all);
  await sleep(5);
  const w = want(sha(init));
  prov.delivered(w, init);
  const before = s.gets;
  const played = await prov.get(w, checks(sha(init)), new AbortController().signal);
  eq('confirm: a copy over HTTPS plays, no peer asked, from no peer', [played === null ? null : sha(played), s.gets - before, prov.fromPeer(sha(init))], [sha(init), 0, false]);
  const first = await prov.confirm(w, checks(sha(init)), new AbortController().signal);
  eq('confirm: a peer is asked for it, and its transfer confirms', [first, s.gets - before, prov.fromPeer(sha(init))], [true, 1, true]);
  const again = await prov.confirm(w, checks(sha(init)), new AbortController().signal);
  eq('confirm: once only: not asked again', [again, s.gets - before], [true, 1]);
  prov.destroy();
}
{
  // A peer that answers `missing`: the copy over HTTPS alone confirms nothing, and still plays.
  const prov = new FileChannelProvider({ root, ...fast });
  serverFor(prov, 'm', all, { mode: 'missing' });
  await sleep(5);
  const w = want(sha(init));
  prov.delivered(w, init);
  const ok = await prov.confirm(w, checks(sha(init)), new AbortController().signal);
  const played = await prov.get(w, checks(sha(init)), new AbortController().signal);
  eq('confirm: no peer sends it: not confirmed, the copy still plays', [ok, prov.fromPeer(sha(init)), played === null ? null : sha(played)], [false, false, sha(init)]);
  prov.destroy();
}
// The provider's waits at 10 times, not 100, below: the 4 s give-up is then 400 ms, which the
// servers' answers come well within on a busy host.
const tenfold = clockAt(10);
{
  // Renditions that share one init probe it at once: their confirmations share one peer
  // transfer, which settles them all. Separate requests would have it sent twice, and then the
  // third answered `missing` (§6.10's two sends).
  const prov = new FileChannelProvider({ root, ...tenfold });
  const s = serverFor(prov, 'shared', all, { delayMs: 20 });
  await sleep(5);
  const w = want(sha(init));
  prov.delivered(w, init);
  const three = await Promise.all(['720p', '480p', '360p'].map((r) => prov.confirm({ ...w, rendition: r }, checks(sha(init)), new AbortController().signal)));
  eq('confirm: three at once share one transfer, each confirmed', [three, s.gets, prov.fromPeer(sha(init))], [[true, true, true], 1, true]);
  prov.destroy();
}
{
  // Each caller's abort is its own: that caller is settled false at once, and the transfer goes
  // on for the others.
  const prov = new FileChannelProvider({ root, ...tenfold });
  const s = serverFor(prov, 'own', all, { delayMs: 40 });
  await sleep(5);
  const w = want(sha(init));
  const quits = new AbortController();
  const a = prov.confirm(w, checks(sha(init)), quits.signal);
  const b = prov.confirm(w, checks(sha(init)), new AbortController().signal);
  await sleep(5);
  quits.abort();
  eq('confirm: an abort settles that caller alone, false', await a, false);
  eq('confirm: the other still confirms, by the one transfer, never cancelled', [await b, s.gets, s.cancels], [true, 1, 0]);
  prov.destroy();
}
{
  // Once no caller waits, the transfer stops (`cancel`), and a later call asks again.
  const prov = new FileChannelProvider({ root, ...tenfold });
  const s = serverFor(prov, 'gone', all, { mode: 'silent' });
  await sleep(5);
  const w = want(sha(init));
  const [c1, c2] = [new AbortController(), new AbortController()];
  const p1 = prov.confirm(w, checks(sha(init)), c1.signal);
  const p2 = prov.confirm(w, checks(sha(init)), c2.signal);
  await sleep(10);
  c1.abort();
  await sleep(10);
  eq('confirm: one caller left: still asked, nothing cancelled', [s.gets, s.cancels], [1, 0]);
  c2.abort();
  await sleep(10);
  eq('confirm: none left: cancelled, both false', [await p1, await p2, s.cancels], [false, false, 1]);
  const c3 = new AbortController();
  const p3 = prov.confirm(w, checks(sha(init)), c3.signal);
  await sleep(10);
  eq('confirm: a later call asks again', s.gets, 2);
  c3.abort();
  eq('confirm: and is settled by its own abort', await p3, false);
  prov.destroy();
}
{
  // A failed confirmation is forgotten: a later call asks again. Two calls at once fail by one
  // transfer, asking as often as one call alone does.
  const prov = new FileChannelProvider({ root, ...fast });
  const s = serverFor(prov, 'fails', all, { mode: 'missing' });
  await sleep(5);
  const w = want(sha(init));
  const one = await prov.confirm(w, checks(sha(init)), new AbortController().signal);
  const alone = s.gets;
  const both = await Promise.all([0, 1].map(() => prov.confirm(w, checks(sha(init)), new AbortController().signal)));
  eq('confirm: failed, then asked again, two callers by one transfer', [one, both, alone > 0, s.gets - alone], [false, [false, false], true, alone]);
  prov.destroy();
}
{
  // Looking for peers wants files (the video room offers only then) and asks for more of them,
  // until a new peer is ready or the wait ends (§6.10 "Starting from a manifest").
  let more = 0;
  const prov = new FileChannelProvider({ root, ...fast, morePeers: () => (more += 1) });
  const looking = prov.lookForPeers(10_000, new AbortController().signal);
  await sleep(1);
  eq('provider: looking for peers wants files and offers to more', [prov.wanting, more], [true, 1]);
  serverFor(prov, 'late', all);
  await looking;
  eq('provider: a new peer ends the wait', [prov.wanting, prov.ready], [false, 1]);
  prov.destroy();
}

// ---- review fixes: drops, replacements, waits, the floor ------------------------------------
/** A server that sends one `data` message every `everyMs` (fake ms), for each file asked, in turn. */
function slowServer(prov: FileChannelProvider, key: string, files: Map<string, Uint8Array>, everyMs: number, room: 'stream' | 'video' = 'stream'): { cancels: () => number } {
  const [page, srv] = pair();
  srv.binaryType = 'arraybuffer';
  const book = new fc.Channel();
  let cancels = 0;
  const open = new Set<number>();
  srv.addEventListener('message', (e) => {
    const r = book.read(new Uint8Array(e.data as ArrayBuffer));
    if (r.t === 'cancelled') {
      cancels += 1;
      open.delete(r.req);
    } else if (r.t === 'request' && r.asked.t === 'file') {
      const req = r.req;
      const sha256 = r.asked.sha;
      const f = files.get(sha256);
      open.add(req);
      void (async () => {
        if (f === undefined) return;
        book.begin(sha256);
        for (const m of fc.dataMessages(req, f)) {
          if (!open.has(req) || srv.readyState !== 'open') return;
          srv.send(m);
          await sleep(everyMs / FAST);
        }
        book.answered(req);
      })();
    }
  });
  srv.send(fc.encode({ t: 'hello', version: 1, flags: fc.FLAG_FILES }));
  prov.add(key, page, room);
  return { cancels: () => cancels };
}
{
  // More bytes than the file may have is a mismatch: the peer is dropped for the session, the
  // session told (to close every connection to it), and a new channel from it closed at once.
  const dropped: string[] = [];
  const prov = new FileChannelProvider({ root, ...fast, onMismatch: (k) => dropped.push(k) });
  const s = serverFor(prov, 'big', all, { mode: 'oversize' });
  await sleep(5);
  const got = await prov.get({ ...want(sha(init)), maxBytes: init.length }, checks(sha(init)), new AbortController().signal);
  eq('provider: oversize is a mismatch: dropped, told', [got, dropped, prov.has('big'), s.ch.readyState], [null, ['big'], false, 'closed']);
  const [again] = pair();
  prov.add('big', again, 'video');
  eq('provider: a dropped peer gets no new channel', again.readyState, 'closed');
  prov.destroy();
}
{
  // A replacement channel starts with no `have`: none of the old channel's counts, and
  // `haveFromAll` waits for the new one's `list`.
  const prov = new FileChannelProvider({ root, ...fast });
  serverFor(prov, 'k', all, { have: { whole: [1], part: [] } }, 'video');
  await sleep(5);
  await prov.haveFromAll(1000, new AbortController().signal);
  prov.learnHashList(['720p', '480p'], new Map());
  eq('provider: the video-room channel names 480p', prov.levels(['720p', '480p']), { whole: ['480p'], part: [] });
  serverFor(prov, 'k', all, { mode: 'silent' }, 'stream');
  await sleep(5);
  eq('provider: its replacement inherits no have', prov.levels(['720p', '480p']), { whole: [], part: [] });
  const t0 = performance.now();
  await prov.haveFromAll(1000, new AbortController().signal);
  eq('provider: haveFromAll waits for the replacement\'s list', (performance.now() - t0) * FAST >= 900, true);
  prov.destroy();
}
{
  // A retiring channel's `missing` answers its own `have`, not its replacement's.
  const prov = new FileChannelProvider({ root, ...fast });
  serverFor(prov, 'k', new Map(), { have: { whole: [1], part: [] }, mode: 'missing', delayMs: 20 }, 'video');
  await sleep(5);
  await prov.haveFromAll(10_000, new AbortController().signal);
  prov.learnHashList(['720p', '480p'], new Map());
  const asked = prov.get(want(sha(init), 'init', false, '480p'), checks(sha(init)), new AbortController().signal);
  await sleep(5);
  serverFor(prov, 'k', all, { have: { whole: [1], part: [] } }, 'stream');
  await sleep(5);
  await prov.haveFromAll(1000, new AbortController().signal);
  const got = await asked;
  eq('provider: the replacement delivers', got === null ? null : sha(got), sha(init));
  eq('provider: the retiring channel\'s missing leaves the replacement\'s have', prov.levels(['720p', '480p']), { whole: ['480p'], part: [] });
  prov.destroy();
}
{
  // The first-peer wait wants files and offers to more of the video room (§6.9), as a file
  // request would: a session whose hash list came from the keep store still finds peers.
  let more = 0;
  const prov = new FileChannelProvider({ root, ...fast, firstPeerWaitMs: 2000, morePeers: () => (more += 1) });
  const waiting = prov.firstPeer(new AbortController().signal);
  await sleep(1);
  eq('provider: the first-peer wait wants files and offers', [prov.wanting, more], [true, 1]);
  serverFor(prov, 'a', all);
  eq('provider: a peer ends it', await waiting, true);
  eq('provider: and wants nothing after', prov.wanting, false);
  prov.destroy();
}
{
  // An aborted look for peers returns at once, offering nothing.
  let more = 0;
  const prov = new FileChannelProvider({ root, ...fast, morePeers: () => (more += 1) });
  const ctl = new AbortController();
  ctl.abort();
  const t0 = performance.now();
  await prov.lookForPeers(10_000, ctl.signal);
  eq('provider: an aborted look for peers: at once, no offer', [more, performance.now() - t0 < 50, prov.wanting], [0, true, false]);
  prov.destroy();
}
{
  // A peer whose `hello` serves nothing wakes the first-peer wait but does not end it: a peer
  // that serves, arriving within it, is still asked first.
  const prov = new FileChannelProvider({ root, ...fast, firstPeerWaitMs: 3000 });
  const asked = prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal);
  await sleep(2);
  serverFor(prov, 'nothing', all, { flags: 0 });
  await sleep(5);
  serverFor(prov, 'serving', all);
  const got = await asked;
  eq('provider: a hello serving nothing does not end the first-peer wait', got === null ? null : sha(got), sha(init));
  prov.destroy();
}
{
  // A channel sending below NFX-17 §4.3's floor (the link rate known, here 50 Mbit/s, so the
  // floor is 1 Mbit/s) is given up on after 4 s, though bytes keep coming; the next peer delivers.
  const meter = new Meter();
  meter.observe(50_000_000, fast.now());
  const prov = new FileChannelProvider({ root, ...fast, random: () => 0, meter });
  const slowFile = bytes(10 * fc.MAX_DATA, 21);
  const files = new Map([[sha(slowFile), slowFile]]);
  // The slow one: one `data` message (about 16 kB) every 1.5 s, about 87 kbit/s.
  const slow = slowServer(prov, 'slow', files, 1500);
  serverFor(prov, 'quick', files);
  await sleep(5);
  const t0 = performance.now();
  const got = await prov.get({ ...want(sha(slowFile), 'hashlist', false, null) }, checks(sha(slowFile)), new AbortController().signal);
  const fakeMs = (performance.now() - t0) * FAST;
  eq('provider: below the floor: given up on, the next peer delivers', [got === null ? null : sha(got), slow.cancels()], [sha(slowFile), 1]);
  eq('provider: after the 4 s window, long before the slow one would end', fakeMs >= 4000 && fakeMs < 14_000, true);
  prov.destroy();
}
{
  // One meter, two producers (NFX-17 §4.3): the file channel's requests and HTTP's (`fetchFile`)
  // take their ids from the meter they share, so no request's bytes count as another's.
  class Spy extends Meter {
    readonly seen: [string, number][] = [];
    override add(now: number, n: number, host: string, request: number): void {
      this.seen.push([host, request]);
      super.add(now, n, host, request);
    }
  }
  const meter = new Spy();
  const prov = new FileChannelProvider({ root, ...fast, meter });
  serverFor(prov, 'm', all);
  await sleep(5);
  const set = new SourceSet();
  set.update([{ url: 'https://o.test', tier: 3, renditions: null, firm: null }], fast.now());
  const never = new AbortController().signal;
  const [overHttp, fromPeer] = await Promise.all([
    fetchFile(
      { path: `${root}/${sha(init)}.mp4`, size: init.length, mediaTime: null, rendition: null },
      { sources: set, meter, fetch: async () => new Response(init.slice()), now: fast.now, sleep: (ms) => fast.sleep(ms, never), bufferAhead: () => 30, verify: checks(sha(init)), once: true },
    ),
    prov.get(want(sha(init)), checks(sha(init)), never),
  ]);
  const ids = (http: boolean): number[] => [...new Set(meter.seen.filter(([h]) => h.startsWith(prov.name) !== http).map(([, r]) => r))];
  eq('meter: both delivered', [overHttp.source, fromPeer === null ? null : sha(fromPeer)], ['https://o.test', sha(init)]);
  eq('meter: HTTP and the file channel never share a request id', [ids(true).length > 0, ids(false).length > 0, ids(true).some((r) => ids(false).includes(r))], [true, true, false]);
  prov.destroy();
}

{
  // A channel's stall is its own: bytes a retiring video-room channel still sends (of a file
  // asked of it before) do not keep a request on its silent replacement from being given up on.
  const prov = new FileChannelProvider({ root, ...fast });
  const long = bytes(20 * fc.MAX_DATA, 23);
  slowServer(prov, 'k', new Map([[sha(long), long]]), 1000, 'video');
  await sleep(5);
  let longDone = false;
  const first = prov.get(want(sha(long), 'hashlist', false, null), checks(sha(long)), new AbortController().signal).then((b) => {
    longDone = true;
    return b;
  });
  await sleep(5);
  const silent = serverFor(prov, 'k', all, { mode: 'silent' }, 'stream');
  await sleep(5);
  const t0 = performance.now();
  const second = prov.get(want(sha(init)), checks(sha(init)), new AbortController().signal);
  // Its `get` (its `list`, unanswered too, is given up on by the same rule).
  const getCancels = (): number => silent.cancels - silent.listCancels;
  while (getCancels() === 0 && (performance.now() - t0) * FAST < 15_000) await sleep(2);
  const fakeMs = (performance.now() - t0) * FAST;
  eq('provider: the replacement is given up on after its own 4 s, the retiring channel still sending', [getCancels(), fakeMs < 9_000, longDone], [1, true, false]);
  prov.destroy();
  await Promise.all([first, second]);
}

// ---- the file channel as a tier of ./src/session-sources.ts ---------------------------------
{
  // At 10 times, not 100: the waits checked below are a second or two wide, which a busy host keeps.
  const SLOW = 10;
  const clk = clockAt(SLOW);
  const never = new AbortController().signal;
  const path = `${root}/${sha(init)}.mp4`;
  /** A session whose one origin serves `init`, noting when (ms after `t0`) it was asked. */
  const sessionOf = (prov: FileChannelProvider, asked: number[], t0: number, http?: () => boolean): SessionSources => {
    const src = new SessionSources(root, [{ url: 'https://o.test' }], {
      providers: [prov],
      meter: prov.meter,
      ...(http ? { http } : {}),
      env: {
        fetch: async () => {
          asked.push(clk.now() - t0);
          return new Response(init.slice());
        },
        now: clk.now,
        sleep: (ms) => clk.sleep(ms, never),
      },
    });
    src.learnFiles([{ sha256: sha(init), role: 'init', size: init.length }], null);
    return src;
  };
  {
    // `peerWaitMs` 10 s: an origin gets a start-up file only once peers have had that wait for it
    // (NFX-10 §6.10 "Starting from a manifest"), not at a fixed 4 s: a peer ready at 6 s delivers.
    const t0 = clk.now();
    const prov = new FileChannelProvider({ root, ...clk, firstPeerWaitMs: 10_000 });
    const asked: number[] = [];
    const got = sessionOf(prov, asked, t0).get(path, checks(sha(init)));
    await sleep(6_000 / SLOW);
    serverFor(prov, 'six', all);
    const r = await got;
    eq('sources: peerWaitMs 10 s: a peer ready at 6 s delivers, the origin asked nothing', [r.source, asked], ['file-channel:', []]);
    prov.destroy();
  }
  {
    // No peer at all: the file channel hands on at the end of the session's first-peer wait, and
    // HTTPS starts then (here 10 s after the session began), not 10 s after the file was asked (2 s).
    const t0 = clk.now();
    const prov = new FileChannelProvider({ root, ...clk, firstPeerWaitMs: 10_000 });
    const asked: number[] = [];
    await sleep(2_000 / SLOW);
    const r = await sessionOf(prov, asked, t0).get(path, checks(sha(init)));
    eq('sources: no peer: HTTPS once the first-peer wait ends, not a whole wait after the file was asked', [r.source, asked.length, (asked[0] ?? 0) >= 9_000 && (asked[0] ?? 0) < 11_900], ['https://o.test', 1, true]);
    prov.destroy();
  }
  {
    // HTTP off (`peers-only`): the file channel, the last tier with a chance, waits for peers with
    // no deadline (past its 10 s waits for a new peer), and no origin is asked. HTTP back on
    // (`recheck`, which `setSegmentSource` calls): the round under way asks the origin too, and it
    // rescues the file though no peer ever came.
    let http = false;
    const t0 = clk.now();
    const prov = new FileChannelProvider({ root, ...clk, firstPeerWaitMs: 1_000 });
    const asked: number[] = [];
    const src = sessionOf(prov, asked, t0, () => http);
    let source: string | null = null;
    const got = src.get(path, checks(sha(init))).then((r) => (source = r.source));
    await sleep(15_000 / SLOW);
    eq('sources: HTTP off: the file channel still waits, the origin asked nothing', [source, asked, prov.wanting], [null, [], true]);
    src.recheck();
    await sleep(2_000 / SLOW);
    eq('sources: HTTP still off: a recheck changes nothing', [source, asked], [null, []]);
    http = true;
    src.recheck();
    await Promise.race([got, sleep(5_000 / SLOW)]);
    await sleep(5);
    eq('sources: HTTP back on: the round under way asks the origin, which rescues the file', [source, asked.length], ['https://o.test', 1]);
    eq('sources: and the file channel stops waiting', prov.wanting, false);
    prov.destroy();
  }
  {
    // HTTPS rescued a start-up file (no peer within the wait): the session's first copy came over
    // HTTPS (`fromProvider` false), and the file channel answers that copy after; a peer that comes
    // later confirms it with a transfer of its own (`confirm`, as lib.ts's probe asks).
    const t0 = clk.now();
    const prov = new FileChannelProvider({ root, ...clk, firstPeerWaitMs: 1_000 });
    const asked: number[] = [];
    const src = sessionOf(prov, asked, t0);
    const one = await src.get(path, checks(sha(init)));
    serverFor(prov, 'later', all);
    await sleep(5);
    const two = await src.get(path, checks(sha(init)));
    eq('sources: HTTPS first, then the file channel\'s copy: from no peer', [one.source, two.source, asked.length, src.fromProvider(path)], ['https://o.test', 'file-channel:', 1, false]);
    const w = src.want(path, undefined);
    eq('sources: a peer that came later confirms it', [w === null ? null : await prov.confirm(w, checks(sha(init)), never), prov.stats.files, asked.length], [true, 1, 1]);
    prov.destroy();
  }
  {
    // A bare root (no video room) and no peer: HTTPS delivers a start-up file once, and the file
    // channel, which keeps it, answers it after with still no peer: the origin is asked once.
    const t0 = clk.now();
    const prov = new FileChannelProvider({ root, ...clk, findsPeers: false });
    const asked: number[] = [];
    const src = sessionOf(prov, asked, t0);
    const one = await src.get(path, checks(sha(init)));
    const two = await src.get(path, checks(sha(init)));
    eq('sources: no peer, no video room: the kept copy answers, the origin asked once', [one.source, two.source, asked.length], ['https://o.test', 'file-channel:', 1]);
    prov.destroy();
  }
}

// ---- step 3 with peers alone (./src/peer-start.ts) ------------------------------------------
/** A wait of `ms` that `wake` ends early. */
const wakeable = (ms: number, wake: AbortSignal): Promise<void> =>
  new Promise<void>((r) => {
    const t = setTimeout(r, ms);
    wake.addEventListener('abort', () => (clearTimeout(t), r()), { once: true });
  });
{
  // Peers alone: a verified level is not enough, the master playlist must verify too (§6.10
  // "Starting from a manifest"). It is asked beside the probes, once at a time, and its slow
  // answer holds no probe back: the levels are probed again on each new peer meanwhile, and
  // once more when it comes, so the levels offered are those peers name then.
  let release: ((ok: boolean) => void) | null = null;
  let masters = 0;
  let picks = 0;
  let mores = 0;
  const began = Date.now();
  const got = await untilStartable({
    pick: async () => ((picks += 1) < 3 ? ['720p'] : ['480p']),
    master: () => {
      masters += 1;
      return new Promise<boolean>((r) => (release = r));
    },
    more: async (wake) => {
      mores += 1;
      if (mores < 3) return wakeable(5, wake);
      // The third wait would last 5 s: the master playlist coming ends it.
      release?.(true);
      await wakeable(5_000, wake);
    },
    forever: true,
    check: () => {},
    log: () => {},
  });
  eq('start: peers alone: the levels picked once the master playlist came', got, ['480p']);
  eq('start: peers alone: probes go on while the master playlist is slow, asked once', [masters, picks, mores], [1, 4, 3]);
  eq('start: peers alone: the master playlist coming ends the wait', Date.now() - began < 2_000, true);
}
{
  // Peers alone, and a master playlist not yet anywhere (no peer had it): asked again on the next
  // round; a level held meanwhile waits for it.
  let masters = 0;
  const calls: string[] = [];
  const got = await untilStartable({
    pick: async () => (calls.push('pick'), ['720p']),
    master: async () => (masters += 1) >= 2,
    more: async (wake) => (calls.push('more'), wakeable(5, wake)),
    forever: true,
    check: () => {},
    log: () => {},
  });
  eq('start: peers alone: a failed master playlist is asked again', [got, masters, calls], [['720p'], 2, ['pick', 'more', 'pick']]);
}
{
  // Peers alone and no level yet: more peers until one verifies; the master playlist, asked at
  // once, is not asked again once it has verified.
  let picks = 0;
  let masters = 0;
  const calls: string[] = [];
  const got = await untilStartable({
    pick: async () => (calls.push('pick'), (picks += 1) >= 3 ? ['480p'] : null),
    master: async () => ((masters += 1), true),
    more: async (wake) => (calls.push('more'), wakeable(5, wake)),
    forever: true,
    check: () => {},
    log: () => {},
  });
  eq('start: peers alone, no level, then one', [got, masters, calls], [['480p'], 1, ['pick', 'more', 'pick', 'more', 'pick']]);
}
{
  // With an origin the master is not asked here (hls.js loads it, and HTTPS can rescue it), and
  // no level means null at once: the origins' renditions are probed instead.
  const calls: string[] = [];
  const level = await untilStartable({
    pick: async () => (calls.push('pick'), ['720p']),
    master: async () => (calls.push('master'), false),
    more: async () => void calls.push('more'),
    forever: false,
    check: () => {},
    log: () => {},
  });
  const none = await untilStartable({
    pick: async () => (calls.push('pick'), null),
    master: async () => (calls.push('master'), false),
    more: async () => void calls.push('more'),
    forever: false,
    check: () => {},
    log: () => {},
  });
  eq('start: with an origin, no master wait and no waiting for peers', [level, none, calls], [['720p'], null, ['pick', 'pick']]);
}
{
  // An abort ends the wait.
  let aborted = false;
  let threw = false;
  try {
    await untilStartable({
      pick: async () => ['720p'],
      master: async () => false,
      more: async () => {
        aborted = true;
      },
      forever: true,
      check: () => {
        if (aborted) throw new Error('aborted');
      },
      log: () => {},
    });
  } catch {
    threw = true;
  }
  eq('start: an abort ends the wait', threw, true);
}

console.log(`files: ${ran - bad}/${ran} ok`);
process.exit(bad === 0 ? 0 : 1);

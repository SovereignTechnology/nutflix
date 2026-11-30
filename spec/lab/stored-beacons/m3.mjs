// M3 of decision record 0115: kind-30464 records on the eight public relays the maintainer
// approved, within his bounds ("Decisions", item 5):
//
//   - one throwaway key, made here and never printed or written; its public key is printed;
//   - namespace nfx:lab-stored-beacons:1, beacon content that names only documentation
//     addresses and `.invalid` hosts (lab.mjs);
//   - kind 30464 only, to these eight relays only, at most 600 events per relay (588 planned);
//   - on each relay, writing stops at its first refusal: an `OK false`, no OK, a CLOSED, a
//     NOTICE, or a disconnect;
//   - the last write for every d is an L = 60 replacement (0115 §4), so nothing outlives the
//     run by more than a minute; no NIP-09 deletions.
//
// Schedule (seconds from the start; 46 minutes in all):
//     0- 242  one record, L = 120, replaced once at 2 s; one-shot REQs to 240 s; then L = 60
//   250-2050  64 lab videos, each republished every 300 s with L = 600: 12.8 writes a minute
//  2050-2650  the same 64 at 20 writes a minute; each video's last write there is L = 60
//      2650   one 16 KiB record, L = 60
//  Every poll asks by `#d`, by `authors` and by `#n` at the same time, on the same connection,
//  and counts where the answers differ, so one filter's empty answer is never read alone.
//
//   node m3.mjs --go --not-after <unix time>      the public run
//   node m3.mjs --plan                            print the schedule's counts, connect to nothing
//   node m3.mjs --lab <ws url>[,...] [--speed N]  the same against lab relays, N times faster
// --not-after refuses to start writing after that time (a re-run that starts late writes
// nothing). Before any write it reads every relay; if one already holds a record in the
// namespace, it stops (an earlier run's records are there): --allow-prior overrides. A relay
// whose answer to that read is not complete gets no writes. Counts are printed every 30 s and
// on SIGTERM, so a run that dies still says how many events each relay was sent.

import { randomBytes } from 'node:crypto';
import {
  KIND_BEACON, KIND_STORED, Key, NS, PUBLIC_RELAYS, Relay, addrOf, dOf, expOf, nip11, selfTest, sizeOf, sleep, storedBeacon, unix,
} from './lab.mjs';

const MAX_EVENTS = 600;
const PROBE = 'lab-probe-120';
const BIG = 'lab-big-16k';
const vid = (i) => `lab-video-${String(i).padStart(2, '0')}`;

const argv = process.argv.slice(2);
const flag = (f) => argv.includes(f);
const arg = (f) => (argv.includes(f) ? argv[argv.indexOf(f) + 1] : undefined);
const lab = arg('--lab')?.split(',');
const speed = lab ? Number(arg('--speed') ?? 1) : 1;
const urls = lab ?? PUBLIC_RELAYS;
if (lab?.some((u) => !/^ws:\/\/(127\.0\.0\.1|localhost)(:\d+)?\/?$/.test(u))) {
  console.error('--lab takes loopback relays only (ws://127.0.0.1:<port>)');
  process.exit(2);
}

function plan() {
  const W = []; // writes, in order
  const P = []; // polls
  // gap: at least this long after the last send, so a slow OK is not followed by a burst
  W.push({ at: 0, video: PROBE, L: 120, phase: 'probe', gap: 1 }, { at: 2, video: PROBE, L: 120, phase: 'probe', gap: 1 });
  for (const t of [1, 3, 10, 20, 30, 40, 50, 60, 70, 80, 90]) P.push({ at: t, what: 'probe' });
  for (let t = 100; t <= 240; t += 5) P.push({ at: t, what: 'probe' });
  W.push({ at: 242, video: PROBE, L: 60, phase: 'probe stop', gap: 1 });
  const P2 = 250;
  for (let r = 0; r < 6; r++) {
    for (let i = 0; i < 64; i++) W.push({ at: P2 + r * 300 + (i * 300) / 64, video: vid(i), i, L: 600, phase: '12.8/min', gap: 3.75 });
    P.push({ at: P2 + (r + 1) * 300 - 2, what: 'state' });
  }
  const P3 = P2 + 1800;
  for (let j = 0; j < 200; j++) {
    const stop = j >= 200 - 64; // each video's last write here
    W.push({ at: P3 + 3 * j, video: vid(j % 64), i: j % 64, L: stop ? 60 : 600, phase: stop ? '20/min, L=60' : '20/min', gap: 2.4 });
  }
  for (const k of [1, 2, 3]) P.push({ at: P3 + 192 * k - 1, what: 'state' });
  const PB = P3 + 600;
  W.push({ at: PB, video: BIG, L: 60, phase: '16 KiB', gap: 2.4, padTo: 16384 });
  for (const t of [PB + 3, PB + 70, PB + 130]) P.push({ at: t, what: 'state' });
  const lastL = new Map();
  for (const w of W) lastL.set(w.video, w.L);
  return { W, P, end: PB + 132, lastL };
}

const S = plan();
if (S.W.length > MAX_EVENTS) throw new Error(`plan has ${S.W.length} writes, over ${MAX_EVENTS}`);
if ([...S.lastL.values()].some((L) => L !== 60)) throw new Error('a d whose last write is not L = 60');
if (flag('--plan')) {
  const by = {};
  for (const w of S.W) by[w.phase] = (by[w.phase] ?? 0) + 1;
  console.log(`M3 plan: ${S.W.length} writes per relay (cap ${MAX_EVENTS}), ${S.P.length} polls, ${S.end} s`);
  console.log(`M3 plan: by phase ${JSON.stringify(by)}; d values ${S.lastL.size}, each last written with L = 60`);
  process.exit(0);
}
if (!lab && !flag('--go')) {
  console.error('m3.mjs writes to public relays: pass --go (and --not-after), or --plan, or --lab');
  process.exit(2);
}
const notAfter = Number(arg('--not-after') ?? (lab ? Infinity : NaN));
if (!(notAfter > 0)) {
  console.error('--not-after <unix time> is required for the public run');
  process.exit(2);
}

// --- per relay ------------------------------------------------------------------------

const t0ms = { v: 0 };
const elapsed = () => Math.round((Date.now() - t0ms.v) / 100) / 10;
const at = (s) => t0ms.v + (s * 1000) / speed;
const sleepUntil = (ms) => sleep(Math.max(0, ms - Date.now()));
const log = (...a) => console.log(`M3 t=${elapsed()}s`, ...a);

class Target {
  constructor(url) {
    this.url = url;
    this.name = url.replace(/^wss?:\/\//, '');
    this.writing = true;
    this.reading = true;
    this.stop = null;
    this.sent = 0;
    this.okTrue = 0;
    this.okMsgs = {};
    this.sendTimes = [];
    this.last = new Map(); // d -> the newest record this relay accepted
    this.results = { big: null, probe: [], state: [] };
    this.maxLate = 0;
    this.conn = null;
    this.reads = 0;
    this.phase = 'precheck';
  }

  halt(reason, detail, { reads = false } = {}) {
    if (this.writing) {
      this.writing = false;
      const now = Date.now();
      this.stop = {
        reason,
        detail: String(detail).slice(0, 300),
        phase: this.phase,
        at_s: elapsed(),
        writes_sent: this.sent,
        writes_last_60s: this.sendTimes.filter((t) => now - t <= 60000 / speed).length,
      };
      log(`${this.name}: STOP writing: ${reason}: ${this.stop.detail} (${this.phase}, after ${this.sent} writes)`);
    }
    if (reads && this.reading) {
      this.reading = false;
      log(`${this.name}: stop reading too`);
    }
  }

  hooks() {
    return {
      onNotice: (m) => this.halt('NOTICE', m, { reads: /rate|limit|slow|too many|spam|block|ban|throttl/i.test(m) }),
      onClosed: (sub, m) => this.halt('CLOSED', `${sub}: ${m}`, { reads: true }),
      onDisconnect: (d) => d.byUs || this.halt('disconnect', `${d.code} ${d.reason}`),
    };
  }

  async connect(hooks = this.hooks()) {
    for (let i = 0; i < 3; i++) {
      try {
        return await new Relay(this.url, hooks).connect();
      } catch (e) {
        log(`${this.name}: connect: ${e.message}`);
        await sleep(10000 / speed);
      }
    }
    return null;
  }

  // Reads use the write connection while it is up, else a new one (reads are allowed any time).
  async reader() {
    if (this.conn?.open) return this.conn;
    if (this.readConn?.open) return this.readConn;
    if (this.reads++ > 20) return null;
    this.readConn = await this.connect();
    return this.readConn;
  }
}

// Each write step is signed once, when the first relay reaches it, and the same event goes to all.
// A d's created_at always grows (only a faster --lab run could otherwise repeat a second).
const signed = new Map();
const lastCreated = new Map();
let key;
let node;
function eventFor(idx) {
  if (!signed.has(idx)) {
    const w = S.W[idx];
    const created_at = Math.max(unix(), (lastCreated.get(w.video) ?? 0) + 1);
    lastCreated.set(w.video, created_at);
    const ev = storedBeacon(key, w.video, { created_at, L: w.L, node, i: w.i ?? 0, padTo: w.padTo ?? 0 });
    if (ev.kind !== KIND_STORED) throw new Error('only kind 30464 is ever written');
    signed.set(idx, ev);
  }
  return signed.get(idx);
}

async function writer(T) {
  for (let idx = 0; idx < S.W.length; idx++) {
    const w = S.W[idx];
    await sleepUntil(Math.max(at(w.at), (T.sendTimes.at(-1) ?? 0) + (w.gap * 1000) / speed));
    T.phase = w.phase;
    if (!T.writing) return;
    if (T.sent >= MAX_EVENTS) return T.halt('cap', `${MAX_EVENTS} events`);
    if (!T.conn?.open) return T.halt('disconnect', 'write connection not open');
    const ev = eventFor(idx);
    T.maxLate = Math.max(T.maxLate, (Date.now() - at(w.at)) / 1000);
    T.sent++;
    T.sendTimes.push(Date.now());
    const r = await T.conn.publish(ev, 15000);
    if (w.video === BIG) T.results.big = { bytes: sizeOf(ev), ok: r.ok, msg: r.msg, ms: r.ms };
    if (r.ok === true) {
      T.okTrue++;
      if (r.msg) T.okMsgs[r.msg] = (T.okMsgs[r.msg] ?? 0) + 1;
      T.last.set(dOf(ev), { id: ev.id, created_at: ev.created_at, exp: expOf(ev), L: w.L });
    } else if (r.ok === false) T.halt('OK false', r.msg);
    else T.halt('no OK', r.msg);
  }
}

// One answer against what the relay had accepted before the REQ was sent (`before`): records
// per d (one expected), older versions than that, live d's missing (of `only`, when the query
// named some), and expired ones returned.
function judge(T, q, before, only) {
  const now = unix();
  const mine = q.events.filter((e) => e.pubkey === key.pub && e.kind === KIND_STORED);
  const byD = new Map();
  for (const e of mine) byD.set(dOf(e), [...(byD.get(dOf(e)) ?? []), e]);
  const wanted = [...before.entries()].filter(([d]) => !only || only.includes(d));
  const ages = mine.map((e) => now - expOf(e)).filter((s) => s > 0);
  return {
    n: mine.length,
    others: q.events.length - mine.length,
    d: byD.size,
    dup: [...byD.values()].filter((v) => v.length > 1).length,
    stale: wanted.filter(([d, l]) => byD.has(d) && !byD.get(d).some((e) => e.created_at >= l.created_at)).length,
    missing: wanted.filter(([d, l]) => l.exp > now && !byD.has(d)).length,
    expired_returned_s: ages.length ? Math.max(...ages) : null,
    ms: q.ms,
    err: q.error ?? q.closed,
  };
}

// The d's on which two complete answers differ, newest record by newest record.
function differ(qa, qb, only) {
  if (!qa.eose || !qb.eose) return null;
  const newest = (q) => {
    const m = new Map();
    for (const e of q.events) {
      if (e.pubkey !== key.pub || e.kind !== KIND_STORED || (only && !only.includes(dOf(e)))) continue;
      if (!m.has(dOf(e)) || m.get(dOf(e)).created_at < e.created_at) m.set(dOf(e), e);
    }
    return m;
  };
  const a = newest(qa);
  const b = newest(qb);
  return [...new Set([...a.keys(), ...b.keys()])].filter((d) => a.get(d)?.id !== b.get(d)?.id).length;
}

async function poller(T) {
  let sample = 0;
  for (const p of S.P) {
    await sleepUntil(at(p.at));
    if (!T.reading) continue;
    const c = await T.reader();
    if (!c) continue;
    const before = new Map(T.last);
    const probeD = addrOf(key.pub, PROBE);
    const ds = [...before.keys()];
    // nothing accepted here: nothing to ask for
    if (p.what === 'state' ? !ds.length : !T.writing && !before.has(probeD)) continue;
    const pick = p.what === 'probe' ? [probeD] : ds.slice((sample++ * 8) % Math.max(ds.length, 1)).slice(0, 8);
    const asks = [
      c.query({ kinds: [KIND_STORED], '#d': pick, limit: 100 }),
      c.query({ kinds: [KIND_STORED], authors: [key.pub], limit: 100 }),
      c.query({ kinds: [KIND_STORED], '#n': [NS], limit: 100 }),
    ];
    // and, for one video, 0115 §5's two reader filters, as a viewer would send them
    const one = p.what === 'state' ? pick[0] : null;
    if (one) {
      const f = { kinds: [KIND_STORED, KIND_BEACON], '#n': [NS], '#a': [one] };
      asks.push(c.query({ ...f, since: unix() - 900 }), c.query({ ...f, authors: [key.pub] }));
    }
    const [qd, qa, qn, qs, qr] = await Promise.all(asks);
    const diff = { d_authors: differ(qd, qa, pick), n_authors: differ(qn, qa) };
    if (one) Object.assign(diff, { since_d: differ(qs, qd, [one]), reader_d: differ(qr, qd, [one]) });
    if (Object.values(diff).some((x) => x)) log(`${T.name}: filters disagree ${JSON.stringify(diff)}`);
    if (p.what === 'probe') {
      const sent = [...signed.entries()].filter(([i]) => S.W[i].video === PROBE).map(([, e]) => e);
      const name = (q) => {
        if (!q.eose) return `err:${q.error ?? q.closed}`;
        const got = q.events.filter((e) => dOf(e) === probeD && e.pubkey === key.pub);
        return got.map((e) => `v${sent.findIndex((x) => x.id === e.id) + 1}`).join('+') || '-';
      };
      const newest = before.get(probeD);
      T.results.probe.push([elapsed(), newest ? unix() - newest.exp : null, name(qd), name(qa), name(qn)]);
    } else {
      const s = { t: elapsed(), d8: judge(T, qd, before, pick), authors: judge(T, qa, before), n: judge(T, qn, before), diff };
      if (one) Object.assign(s, { since: judge(T, qs, before, [one]), reader: judge(T, qr, before, [one]) });
      T.results.state.push(s);
    }
  }
}

async function precheck(T) {
  T.nip11 = await nip11(T.url);
  // Read on a connection of its own: a filter a relay will not serve is not a refusal to write.
  // One that says no to us (rate, block, auth, payment) is, and stops the relay before any write.
  const no = /rate|limit|slow|too many|spam|block|ban|throttl|auth|restrict|pay/i;
  const said = [];
  const read = await T.connect({
    onNotice: (m) => { said.push(`NOTICE ${m}`); if (no.test(m)) T.halt('NOTICE before any write', m, { reads: true }); },
    onClosed: (sub, m) => { said.push(`CLOSED ${sub}: ${m}`); if (no.test(m)) T.halt('CLOSED before any write', m, { reads: true }); },
  });
  if (!read) {
    T.halt('unreachable', 'no connection in 3 tries', { reads: true });
    return;
  }
  // asked by namespace and by kind alone at once: one filter's empty answer is not trusted
  const [byN, byKind] = await Promise.all([
    read.query({ kinds: [KIND_STORED], '#n': [NS], limit: 100 }),
    read.query({ kinds: [KIND_STORED], limit: 100 }),
  ]);
  const inNs = (e) => e.tags.some((t) => t[0] === 'n' && t[1] === NS);
  T.prior = Math.max(byN.events.filter(inNs).length, byKind.events.filter(inNs).length);
  T.prior_read = { by_n: byN.events.length, by_kind: byKind.events.length, by_kind_in_ns: byKind.events.filter(inNs).length, eose: [byN.eose, byKind.eose] };
  if (!byN.eose) T.halt('prior read not confirmed', byN.error ?? byN.closed);
  // M2 again, read only: ephemeral events a new REQ returns now
  const eph = {};
  for (const k of [24133, 20464]) {
    const q = await read.query({ kinds: [k], limit: 50 });
    const ages = q.events.map((e) => unix() - e.created_at);
    eph[k] = { n: q.events.length, age_s: ages.length ? [Math.min(...ages), Math.max(...ages)] : null, err: q.error ?? q.closed };
  }
  T.ephemeral_read = eph;
  T.precheck_said = said;
  read.close();
  if (!T.writing) return;
  T.conn = await T.connect();
  if (!T.conn) T.halt('unreachable', 'no write connection in 3 tries', { reads: true });
}

async function main() {
  selfTest();
  const targets = urls.map((u) => new Target(u));
  console.log(`M3 start ${new Date().toISOString()} ${lab ? `LAB x${speed}` : 'PUBLIC'} relays=${targets.length}`);
  t0ms.v = Date.now();
  await Promise.all(targets.map(precheck));
  const prior = targets.filter((T) => T.prior > 0);
  if (prior.length && !flag('--allow-prior')) {
    console.log(`M3 ABORT: records in ${NS} already on ${prior.map((T) => T.name).join(', ')}; nothing written`);
    process.exit(3);
  }
  if (unix() > notAfter) {
    console.log(`M3 ABORT: it is past --not-after ${notAfter}; nothing written`);
    process.exit(4);
  }
  key = new Key(); // the throwaway key: in memory only, forgotten at the end
  node = randomBytes(32).toString('hex');
  console.log(`M3 pubkey ${key.pub}`);
  for (const T of targets) {
    console.log(`M3 ${T.name} nip11 ${JSON.stringify(T.nip11)} ephemeral_read ${JSON.stringify(T.ephemeral_read)} prior_read ${JSON.stringify(T.prior_read)} said ${JSON.stringify(T.precheck_said)}`);
  }
  t0ms.v = Date.now();
  const counts = () => log('sent', targets.map((T) => `${T.name}=${T.sent}${T.writing ? '' : '!'}`).join(' '));
  const status = setInterval(counts, 30000 / speed);
  for (const sig of ['SIGTERM', 'SIGINT', 'SIGHUP']) {
    process.on(sig, () => {
      key.forget();
      console.log(`M3 ${sig}: stopped early`);
      counts();
      process.exit(5);
    });
  }
  await Promise.all(targets.flatMap((T) => [writer(T), poller(T)]));
  clearInterval(status);
  key.forget();
  for (const T of targets) {
    T.conn?.close();
    T.readConn?.close();
  }
  console.log('M3 results');
  for (const T of targets) {
    const polls = T.results.state.flatMap((s) => [s.authors, s.n, s.d8, s.since, s.reader].filter(Boolean));
    const ok = polls.filter((p) => !p.err);
    const diffs = T.results.state.flatMap((s) => Object.values(s.diff));
    // a probe row: [t, seconds past the newest accepted record's expiration, by #d, by authors, by #n]
    const probeHit = (p) => p.slice(2).some((g) => g.startsWith('v'));
    const expiredAges = [
      ...polls.map((p) => p.expired_returned_s).filter((x) => x !== null),
      ...T.results.probe.filter((p) => p[1] > 0 && probeHit(p)).map((p) => p[1]),
    ];
    const left = [...T.last.values()].filter((l) => l.L !== 60);
    const r = {
      events_sent: T.sent,
      ok_true: T.okTrue,
      ok_messages: T.okMsgs,
      stop: T.stop,
      polls: polls.length,
      polls_failed: polls.length - ok.length,
      polls_with_dup: ok.filter((p) => p.dup).length,
      polls_with_stale: ok.filter((p) => p.stale).length,
      polls_with_missing: ok.filter((p) => p.missing).length,
      filters_disagreed: diffs.filter((x) => x).length,
      probe_filters_disagreed: T.results.probe.filter((p) => new Set(p.slice(2)).size > 1).length,
      left_without_L60: left.length,
      expired_returned_max_s: expiredAges.length ? Math.max(...expiredAges) : null,
      big: T.results.big,
      notices: T.conn?.notices ?? [],
      closed: T.conn?.closedSubs ?? [],
      auth_challenges: (T.conn?.auth ?? 0) + (T.readConn?.auth ?? 0),
      disconnect: T.conn?.disconnect ?? null,
      max_late_s: Math.round(T.maxLate * 10) / 10,
    };
    console.log(`M3 ${T.name} result ${JSON.stringify(r)}`);
    console.log(`M3 ${T.name} probe ${JSON.stringify(T.results.probe)}`);
    console.log(`M3 ${T.name} state ${JSON.stringify(T.results.state)}`);
  }
  console.log(`M3 end ${new Date().toISOString()}`);
}

main().then(
  () => process.exit(0),
  (e) => {
    key?.forget();
    console.error(`M3 failed: ${e.stack ?? e}`);
    process.exit(1);
  },
);

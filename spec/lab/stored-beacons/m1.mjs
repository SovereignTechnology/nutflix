// M1 of decision record 0115: what lab relays do with kind-30464 stored beacons.
//
//   node m1.mjs <name>=<ws url>...
//
// Every relay gets the same checks at once, each on its own connection:
//   replace   a record with d = a is stored, a newer one replaces it, an older one is refused;
//             0115 §5's two reader filters find it; a live subscriber is sent a new record
//   expired   a record whose expiration has passed is refused on write
//   lapse     a record that expires 5 s after it is written: how long a fresh REQ still
//             returns it after its expiration
//   big       a record of 16 KiB
//   ephemeral kind-20464 beacons (TTL 120, as NFX-03 allows, and TTL 900, outside it): up to
//             what age a new REQ returns them
//   flood     the creator's record for one `a`, then 10,000 records for it from fresh keys:
//             does 0115 §5's `authors` filter still return the creator's, and how fast
// It prints one `M1 <relay> <check> <json>` line per result and a summary at the end.

import { randomBytes } from 'node:crypto';
import {
  KIND_BEACON, KIND_STORED, Key, NS, Relay, addrOf, dOf, ephemeralBeacon, expOf, nip11,
  selfTest, sizeOf, sleep, storedBeacon, unix,
} from './lab.mjs';

const FLOOD = Number(process.env.M1_FLOOD ?? 10000);
const relays = process.argv.slice(2).map((s) => {
  const i = s.indexOf('=');
  return { name: s.slice(0, i), url: s.slice(i + 1) };
});
if (!relays.length) {
  console.error('usage: node m1.mjs <name>=<ws url>...');
  process.exit(2);
}

const out = (relay, check, r) => console.log(`M1 ${relay} ${check} ${JSON.stringify(r)}`);
const connect = (url) => new Relay(url).connect();
const label = (vs) => (ev) => Object.entries(vs).find(([, v]) => v.id === ev.id)?.[0] ?? 'other';
const node = randomBytes(32).toString('hex');

async function replace(url) {
  const c = await connect(url);
  const key = new Key();
  const video = 'lab-replace';
  const a = addrOf(key.pub, video);
  const now = unix();
  const v = {
    v1: storedBeacon(key, video, { created_at: now - 20, node }),
    v2: storedBeacon(key, video, { created_at: now - 10, node }),
    v0: storedBeacon(key, video, { created_at: now - 30, node }),
  };
  const r = { bytes: sizeOf(v.v1) };
  r.write_v1 = await c.publish(v.v1);
  r.write_v2_newer = await c.publish(v.v2);
  r.by_d_after_newer = (await c.query({ kinds: [KIND_STORED], '#d': [a] })).events.map(label(v));
  r.write_v0_older = await c.publish(v.v0);
  r.by_d_after_older = (await c.query({ kinds: [KIND_STORED], '#d': [a] })).events.map(label(v));
  const f1 = { kinds: [KIND_STORED, KIND_BEACON], '#n': [NS], '#a': [a], since: now - 900 };
  const f2 = { kinds: [KIND_STORED, KIND_BEACON], '#n': [NS], '#a': [a], authors: [key.pub] };
  r.reader_since = (await c.query(f1)).events.map(label(v));
  r.reader_authors = (await c.query(f2)).events.map(label(v));
  // a live subscriber: does a record written after EOSE reach it?
  const seen = [];
  const stop = c.subscribe({ kinds: [KIND_STORED], '#d': [a] }, (ev) => seen.push(ev.id));
  await sleep(1000);
  const v3 = storedBeacon(key, video, { created_at: now, node });
  const w3 = await new Relay(url).connect().then(async (c2) => {
    const res = await c2.publish(v3);
    c2.close();
    return res;
  });
  await sleep(2000);
  stop();
  r.live_write_v3 = w3;
  r.live_sub_got_v3 = seen.includes(v3.id);
  r.replaced = r.by_d_after_newer.join() === 'v2' && r.by_d_after_older.join() === 'v2';
  key.forget();
  c.close();
  return r;
}

async function expired(url) {
  const c = await connect(url);
  const key = new Key();
  const ev = storedBeacon(key, 'lab-expired', { created_at: unix() - 120, L: 60, node });
  const r = { write: await c.publish(ev) };
  r.returned = (await c.query({ kinds: [KIND_STORED], '#d': [dOf(ev)] })).events.length;
  r.refused = r.write.ok === false;
  key.forget();
  c.close();
  return r;
}

async function lapse(url) {
  const c = await connect(url);
  const key = new Key();
  const ev = storedBeacon(key, 'lab-lapse', { created_at: unix(), L: 5, node });
  const exp = expOf(ev);
  const r = { write: await c.publish(ev), polls: [] };
  let last = null;
  let firstGone = null;
  while (unix() < exp + 120) {
    const q = await c.query({ kinds: [KIND_STORED], '#d': [dOf(ev)] });
    const t = Date.now() / 1000 - exp;
    const here = q.events.some((e) => e.id === ev.id);
    if (here && t >= 0) last = t;
    if (!here && t >= 0 && firstGone === null) firstGone = t;
    if (here && firstGone !== null) r.returned_again_at = t;
    r.polls.push(here ? 1 : 0);
    if (firstGone !== null && t > firstGone + 30) break;
    await sleep(1000);
  }
  r.polls = r.polls.join('');
  r.returned_after_expiry_s = last === null ? 0 : Math.round(last * 10) / 10;
  r.first_absent_after_expiry_s = firstGone === null ? null : Math.round(firstGone * 10) / 10;
  key.forget();
  c.close();
  return r;
}

async function big(url) {
  const c = await connect(url);
  const key = new Key();
  const ev = storedBeacon(key, 'lab-big-16k', { node, padTo: 16384 });
  const r = { bytes: sizeOf(ev), write: await c.publish(ev) };
  const q = await c.query({ kinds: [KIND_STORED], '#d': [dOf(ev)] });
  r.returned_intact = q.events.some((e) => e.id === ev.id && e.content === ev.content);
  key.forget();
  c.close();
  return r;
}

async function ephemeral(url) {
  const c = await connect(url);
  const key = new Key();
  const e120 = ephemeralBeacon(key, 'lab-ephemeral-a', { ttl: 120, node });
  const e900 = ephemeralBeacon(key, 'lab-ephemeral-b', { ttl: 900, node });
  const t0 = e120.created_at;
  const r = { write_ttl120: await c.publish(e120), write_ttl900: await c.publish(e900), polls: [] };
  const ages = [2, 10, 30, 60, 90, 115, 125, 135, 180, 240, 290, 305, 320, 340];
  r.ttl120_returned_up_to_s = null;
  r.ttl900_returned_up_to_s = null;
  for (const age of ages) {
    await sleep(Math.max(0, (t0 + age) * 1000 - Date.now()));
    const q = await c.query({ kinds: [KIND_BEACON], authors: [key.pub] });
    const got = new Set(q.events.map((e) => e.id));
    const a = unix() - t0;
    r.polls.push([a, got.has(e120.id) ? 1 : 0, got.has(e900.id) ? 1 : 0]);
    if (got.has(e120.id)) r.ttl120_returned_up_to_s = a;
    if (got.has(e900.id)) r.ttl900_returned_up_to_s = a;
  }
  key.forget();
  c.close();
  return r;
}

// Signed once and sent to every relay: the same 10,000 events everywhere.
function floodEvents() {
  const creator = new Key();
  const video = 'lab-flood';
  const now = unix();
  const own = storedBeacon(creator, video, { created_at: now - 30, node });
  const evs = [];
  for (let i = 0; i < FLOOD; i++) {
    const k = new Key();
    const opts = { created_at: now - 20 + (i % 10), node: randomBytes(32).toString('hex'), i };
    evs.push(storedBeacon(k, video, { ...opts, creator: creator.pub }));
    k.forget();
  }
  creator.forget();
  return { creator: creator.pub, a: addrOf(creator.pub, video), own, evs };
}

async function flood(url, F) {
  const c = await connect(url);
  const r = { write_own: await c.publish(F.own) };
  const t0 = Date.now();
  const results = new Array(F.evs.length);
  let next = 0;
  let refusedInARow = 0; // a relay that refuses everything is not sent all 10,000
  await Promise.all(
    Array.from({ length: 100 }, async () => {
      while (next < F.evs.length && c.open && refusedInARow < 300 && Date.now() - t0 < 600000) {
        const i = next++;
        results[i] = await c.publish(F.evs[i], 30000);
        refusedInARow = results[i].ok === true ? 0 : refusedInARow + 1;
      }
    }),
  );
  r.write_s = (Date.now() - t0) / 1000;
  r.accepted = results.filter((x) => x?.ok === true).length;
  const refusals = {};
  results.forEach((x, i) => {
    if (x && x.ok !== true) {
      const k = (x.msg || '(no message)').slice(0, 80);
      refusals[k] ??= { n: 0, first_at: i };
      refusals[k].n++;
    }
  });
  r.refusals = refusals;
  r.unsent = results.filter((x) => x === undefined).length;
  r.disconnect = c.disconnect;
  const fresh = c.open ? c : await connect(url);
  const qOwn = await fresh.query({ kinds: [KIND_STORED], '#n': [NS], '#a': [F.a], authors: [F.creator] });
  r.authors_creator = { found_own: qOwn.events.some((e) => e.id === F.own.id), n: qOwn.events.length, ms: qOwn.ms, eose: qOwn.eose, error: qOwn.error };
  const rated = F.evs.slice(0, 15).map((e) => e.pubkey);
  const q16 = await fresh.query({ kinds: [KIND_STORED, KIND_BEACON], '#n': [NS], '#a': [F.a], authors: [F.creator, ...rated] });
  r.authors_creator_plus_15 = { n: q16.events.length, found_own: q16.events.some((e) => e.id === F.own.id), ms: q16.ms, eose: q16.eose };
  const now = unix();
  const qAll = await fresh.query({ kinds: [KIND_STORED, KIND_BEACON], '#n': [NS], '#a': [F.a], since: now - 900 });
  r.since_no_authors = { n: qAll.events.length, found_own: qAll.events.some((e) => e.id === F.own.id), ms: qAll.ms, eose: qAll.eose };
  const qMax = await fresh.query({ kinds: [KIND_STORED], '#a': [F.a], limit: FLOOD + 10 });
  r.limit_all = { n: qMax.events.length, ms: qMax.ms, eose: qMax.eose };
  fresh.close();
  if (fresh !== c) c.close();
  return r;
}

let failures = 0;
async function guard(name, check, fn) {
  try {
    const r = await fn();
    out(name, check, r);
    return r;
  } catch (e) {
    failures++;
    const r = { error: String(e.message ?? e) };
    out(name, check, r);
    return r;
  }
}

async function main() {
  selfTest();
  console.log(`M1 start ${new Date().toISOString()} relays=${relays.map((r) => r.name).join(',')} flood=${FLOOD}`);
  const F = floodEvents();
  console.log(`M1 flood signed ${F.evs.length} events, ${sizeOf(F.evs[0])} bytes each`);
  const summary = {};
  await Promise.all(
    relays.map(async ({ name, url }) => {
      const s = (summary[name] = {});
      s.nip11 = await guard(name, 'nip11', () => nip11(url));
      s.replace = await guard(name, 'replace', () => replace(url));
      s.expired = await guard(name, 'expired', () => expired(url));
      s.big = await guard(name, 'big', () => big(url));
      const [lapseR, ephR] = await Promise.all([
        guard(name, 'lapse', () => lapse(url)),
        guard(name, 'ephemeral', () => ephemeral(url)),
      ]);
      s.lapse = lapseR;
      s.ephemeral = ephR;
      s.flood = await guard(name, 'flood', () => flood(url, F));
    }),
  );
  console.log('M1 summary');
  for (const [name, s] of Object.entries(summary)) {
    const msg = (w) => (w ? `${w.ok}${w.msg ? ` "${w.msg}"` : ''}` : 'n/a');
    console.log(
      [
        `  ${name}:`,
        `accepted=${msg(s.replace?.write_v1)}`,
        `replaced=${s.replace?.replaced}`,
        `older=${msg(s.replace?.write_v0_older)}`,
        `live=${s.replace?.live_sub_got_v3}`,
        `expired_write=${msg(s.expired?.write)}`,
        `returned_after_expiry_s=${s.lapse?.returned_after_expiry_s}`,
        `16KiB=${msg(s.big?.write)} (${s.big?.bytes} B)`,
        `eph120_up_to_s=${s.ephemeral?.ttl120_returned_up_to_s}`,
        `eph900_up_to_s=${s.ephemeral?.ttl900_returned_up_to_s}`,
        `flood_accepted=${s.flood?.accepted}/${FLOOD} in ${s.flood?.write_s}s`,
        `authors_found_own=${s.flood?.authors_creator?.found_own} (${s.flood?.authors_creator?.ms} ms)`,
        `since_found_own=${s.flood?.since_no_authors?.found_own} (n=${s.flood?.since_no_authors?.n})`,
      ].join(' '),
    );
  }
  console.log(`M1 end ${new Date().toISOString()} relays=${relays.length} failed_checks=${failures}`);
}

main().then(
  () => process.exit(failures ? 1 : 0),
  (e) => {
    console.error(`M1 failed: ${e.stack ?? e}`);
    process.exit(1);
  },
);

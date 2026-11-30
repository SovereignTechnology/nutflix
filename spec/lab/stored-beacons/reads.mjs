// Read only, publishes nothing: on each of the eight relays, does a filtered REQ for kind-20464
// beacons return what an unfiltered one does, at the same time, on the same connection?
//
//   node reads.mjs
//
// For 80 s: an unfiltered REQ and one filtered by `#n` (the two Nutflix networks). Then, for
// 80 s: a fresh unfiltered REQ and one filtered by `#a`, for the videos just seen. An event
// counts as missing from one side only if the other side got it at least 5 s before the end.
// It prints counts only, one `READS <relay> <json>` line each.

import { KIND_BEACON, PUBLIC_RELAYS, Relay, selfTest, sleep } from './lab.mjs';

const NETWORKS = ['nfx:mainnet:1', 'nfx:testnet:1'];
const tag = (e, n) => e.tags.find((t) => t[0] === n)?.[1];

// Two REQs opened back to back on one connection; `keep` picks, from the unfiltered side, the
// events the filtered side should have had too.
async function pair(c, filter, keep, seconds) {
  const t0 = Date.now();
  const side = () => ({ got: new Map(), eose_ms: null, stored: 0 });
  const U = side();
  const F = side();
  const on = (s) => (e) => {
    if (s.got.has(e.id)) return;
    s.got.set(e.id, { e, at: Date.now() });
    if (s.eose_ms === null) s.stored++;
  };
  const eose = (s) => () => (s.eose_ms ??= Date.now() - t0);
  const stopU = c.subscribe({ kinds: [KIND_BEACON], limit: 200 }, on(U), eose(U));
  const stopF = c.subscribe({ kinds: [KIND_BEACON], limit: 200, ...filter }, on(F), eose(F));
  await sleep(seconds * 1000);
  stopU();
  stopF();
  const end = Date.now();
  const inTime = ({ at }) => at < end - 5000;
  const wanted = [...U.got.entries()].filter(([, v]) => keep(v.e));
  return {
    events: [...U.got.values()].map((v) => v.e),
    r: {
      unfiltered: U.got.size,
      unfiltered_matching: wanted.length,
      filtered: F.got.size,
      only_unfiltered: wanted.filter(([id, v]) => inTime(v) && !F.got.has(id)).length,
      only_filtered: [...F.got.entries()].filter(([id, v]) => inTime(v) && !U.got.has(id)).length,
      seeders: new Set(wanted.map(([, v]) => v.e.pubkey)).size,
      stored_before_eose: [U.stored, F.stored],
      eose_ms: [U.eose_ms, F.eose_ms],
      open_at_end: c.open,
    },
  };
}

async function read(url) {
  const name = url.replace('wss://', '');
  const out = {};
  try {
    const c = await new Relay(url).connect();
    const n = await pair(c, { '#n': NETWORKS }, (e) => NETWORKS.includes(tag(e, 'n')), 80);
    out.by_n = n.r;
    const as = [...new Set(n.events.map((e) => tag(e, 'a')).filter(Boolean))].slice(0, 8);
    out.videos_seen = as.length;
    if (as.length) out.by_a = (await pair(c, { '#a': as }, (e) => as.includes(tag(e, 'a')), 80)).r;
    out.closed = c.closedSubs.map((x) => x.msg);
    out.notices = c.notices.map((x) => x.msg);
    out.disconnect = c.disconnect;
    c.close();
  } catch (e) {
    out.error = String(e.message ?? e);
  }
  console.log(`READS ${name} ${JSON.stringify(out)}`);
  return !out.error;
}

selfTest();
console.log(`READS start ${new Date().toISOString()}`);
const done = await Promise.all(PUBLIC_RELAYS.map(read));
console.log(`READS end ${new Date().toISOString()} answered=${done.filter(Boolean).length}/${done.length}`);
process.exit(0);

// The small Nostr client the stored-beacon measurements share (decision record 0115).
// Node 22 or later, no dependencies: the global WebSocket, and node:crypto for BIP340.
//
// Keys live only in memory. A Key keeps its secret in a private field, which neither
// console.log, util.inspect nor JSON.stringify can reach, and nothing here writes it out.

import { createECDH, createHash, randomBytes } from 'node:crypto';

export const NS = 'nfx:lab-stored-beacons:1'; // NFX-01 §2's custom form; no client reads it
export const KIND_STORED = 30464; // the stored beacon 0115 proposes
export const KIND_BEACON = 20464; // the ephemeral beacon, NFX-03

// The eight general relays 0115's M3 names; nothing here writes to any other public relay.
export const PUBLIC_RELAYS = [
  'wss://relay.primal.net',
  'wss://relay.ditto.pub',
  'wss://relay.damus.io',
  'wss://nos.lol',
  'wss://nostr.mom',
  'wss://offchain.pub',
  'wss://relay.nostr.net',
  'wss://relay.snort.social',
];

export const unix = () => Math.floor(Date.now() / 1000);
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// --- BIP340 --------------------------------------------------------------------------

const N = 0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;

const sha256 = (...parts) => {
  const h = createHash('sha256');
  for (const p of parts) h.update(p);
  return h.digest();
};
const tagged = (tag, ...parts) => {
  const t = sha256(Buffer.from(tag));
  return sha256(t, t, ...parts);
};
const toBig = (b) => BigInt('0x' + Buffer.from(b).toString('hex'));
const to32 = (n) => Buffer.from(n.toString(16).padStart(64, '0'), 'hex');

// n·G, computed by OpenSSL as an ECDH public key: its x coordinate and whether y is odd.
function mulG(n) {
  const ecdh = createECDH('secp256k1');
  ecdh.setPrivateKey(to32(n));
  const p = ecdh.getPublicKey(null, 'compressed');
  return [p.subarray(1), p[0] === 3];
}

export class Key {
  #d;
  constructor(seed = randomBytes(32)) {
    const d = toBig(seed);
    if (d === 0n || d >= N) throw new Error('key out of range');
    const [x, odd] = mulG(d);
    this.#d = odd ? N - d : d; // BIP340: the scalar whose point has an even y
    this.pub = x.toString('hex');
  }

  // BIP340 Sign (bitcoin/bips, bip-0340.mediawiki "Default Signing").
  sign(msg, aux = randomBytes(32)) {
    if (this.#d === undefined) throw new Error('key forgotten');
    const px = Buffer.from(this.pub, 'hex');
    const t = to32(this.#d ^ toBig(tagged('BIP0340/aux', aux)));
    const k0 = toBig(tagged('BIP0340/nonce', t, px, msg)) % N;
    if (k0 === 0n) throw new Error('zero nonce');
    const [rx, odd] = mulG(k0);
    const k = odd ? N - k0 : k0;
    const e = toBig(tagged('BIP0340/challenge', rx, px, msg)) % N;
    return Buffer.concat([rx, to32((k + e * this.#d) % N)]);
  }

  forget() {
    this.#d = undefined;
  }

  toJSON() {
    return { pub: this.pub };
  }

  [Symbol.for('nodejs.util.inspect.custom')]() {
    return `Key(${this.pub})`;
  }
}

// BIP340 test vector 0 (bitcoin/bips, bip-0340/test-vectors.csv): scalar 3, aux and message zero.
const V0_PUB = 'f9308a019258c31049344f85f89d5229b531c845836f99b08601f113bce036f9';
const V0_SIG =
  'e907831f80848d1069a5371b402410364bdf1c5f8307b0084c55f1ce2dca8215' +
  '25f66a4a85ea8b71e482a74f382d2ce5ebeee8fdb2172f477df4900d310536c0';

export function selfTest() {
  const k = new Key(to32(3n));
  const sig = k.sign(Buffer.alloc(32), Buffer.alloc(32)).toString('hex');
  k.forget();
  if (k.pub !== V0_PUB || sig !== V0_SIG) throw new Error('BIP340 self-test failed');
}

// --- events --------------------------------------------------------------------------

export function signEvent(key, { kind, created_at, tags, content }) {
  const pubkey = key.pub;
  const id = sha256(Buffer.from(JSON.stringify([0, pubkey, created_at, kind, tags, content])))
    .toString('hex');
  const sig = key.sign(Buffer.from(id, 'hex')).toString('hex');
  return { id, pubkey, created_at, kind, tags, content, sig };
}

export const addrOf = (creator, video) => `38504:${creator}:${NS}:${video}`;
export const sizeOf = (ev) => Buffer.byteLength(JSON.stringify(ev));
export const expOf = (ev) => Number(ev.tags.find((t) => t[0] === 'expiration')?.[1]);
export const dOf = (ev) => ev.tags.find((t) => t[0] === 'd')?.[1];

// Beacon content (NFX-03 §4) that names nothing real: documentation addresses (RFC 5737,
// RFC 3849), `.invalid` hosts (RFC 2606), a random node id, and tickets that are random
// text, not iroh tickets. Its size is close to the vector beacon's (spec/test-vectors).
export function labContent(video, node, i = 0) {
  const ticket = () => 'lab' + randomBytes(86).toString('hex');
  return {
    v: 1,
    video: `${NS}:${video}`,
    endpoints: [
      {
        t: 'iroh',
        node,
        relay: 'https://iroh-relay.invalid/',
        addrs: [`203.0.113.${(i % 254) + 1}:11204`, `[2001:db8::${(i % 65535) + 1}]:11204`],
        tickets: { '720p': ticket(), meta: ticket() },
      },
      { t: 'https', url: 'https://seed.invalid/nfx', renditions: ['720p'] },
      { t: 'webrtc', tracker_urls: ['wss://tracker.invalid/announce'], renditions: ['720p'] },
    ],
    chunks: 'all',
    price_hint: 1,
    accepts_mints: ['https://mint.invalid'],
    free: false,
  };
}

// A kind-30464 record as 0115 §2 shapes it: d = a, n, a, NIP-40 expiration = created_at + L.
// `padTo` grows the content with more `.invalid` https endpoints until the event is at most
// that many bytes, for the 16 KiB case.
// `creator` names another key's video (a fresh key's record for the creator's video).
export function storedBeacon(key, video, { created_at = unix(), L = 600, node, i = 0, padTo = 0, creator } = {}) {
  const a = addrOf(creator ?? key.pub, video);
  const content = labContent(video, node ?? randomBytes(32).toString('hex'), i);
  const make = () =>
    signEvent(key, {
      kind: KIND_STORED,
      created_at,
      tags: [['d', a], ['n', NS], ['a', a], ['expiration', String(created_at + L)]],
      content: JSON.stringify(content),
    });
  let ev = make();
  if (padTo) {
    // ~60 bytes an endpoint; add them in one go, then trim to fit
    let n = 0;
    const grow = (k) => {
      for (let j = 0; j < k; j++) content.endpoints.push({ t: 'https', url: `https://seed-${++n}.invalid/nfx` });
    };
    grow(Math.max(0, Math.floor((padTo - sizeOf(ev)) / 45)));
    ev = make();
    while (sizeOf(ev) > padTo) {
      content.endpoints.pop();
      ev = make();
    }
  }
  return ev;
}

// A kind-20464 beacon (NFX-03 §1): n, a, expiration = created_at + TTL.
export function ephemeralBeacon(key, video, { created_at = unix(), ttl = 120, node } = {}) {
  const a = addrOf(key.pub, video);
  return signEvent(key, {
    kind: KIND_BEACON,
    created_at,
    tags: [['n', NS], ['a', a], ['expiration', String(created_at + ttl)]],
    content: JSON.stringify(labContent(video, node ?? randomBytes(32).toString('hex'))),
  });
}

// --- relays --------------------------------------------------------------------------

// One WebSocket to one relay. `publish` resolves with the relay's OK, `query` is a one-shot
// REQ (events until EOSE, then CLOSE), `subscribe` keeps a REQ open. A NOTICE, a CLOSED, an
// AUTH challenge (never answered: answering would publish a kind-22242 event) and the
// disconnect are recorded and passed to the hooks.
export class Relay {
  #ws = null;
  #ok = new Map();
  #subs = new Map();
  #n = 0;

  constructor(url, hooks = {}) {
    this.url = url;
    this.hooks = hooks; // onNotice(msg), onClosed(subId, msg), onDisconnect({code, reason})
    this.notices = [];
    this.closedSubs = [];
    this.auth = 0;
    this.disconnect = null;
  }

  get open() {
    return this.#ws !== null;
  }

  connect(ms = 15000) {
    return new Promise((resolve, reject) => {
      let opened = false;
      const ws = new WebSocket(this.url);
      ws.binaryType = 'arraybuffer';
      const timer = setTimeout(() => {
        if (!opened) {
          try { ws.close(); } catch {}
          reject(new Error(`no connection within ${ms} ms`));
        }
      }, ms);
      ws.onopen = () => {
        opened = true;
        clearTimeout(timer);
        this.#ws = ws;
        resolve(this);
      };
      ws.onerror = () => {};
      ws.onclose = (e) => {
        clearTimeout(timer);
        if (!opened) return reject(new Error(`connection failed (${e.code} ${e.reason || ''})`.trim()));
        this.#ws = null;
        this.disconnect = { code: e.code, reason: String(e.reason || ''), at: unix(), byUs: !!this.closing };
        for (const w of this.#ok.values()) w({ ok: null, msg: 'disconnected' });
        this.#ok.clear();
        for (const s of this.#subs.values()) s.done({ error: 'disconnected' });
        this.#subs.clear();
        this.hooks.onDisconnect?.(this.disconnect);
      };
      ws.onmessage = (e) => this.#onMessage(e.data);
    });
  }

  close() {
    this.closing = true;
    try { this.#ws?.close(1000); } catch {}
  }

  #send(msg) {
    try {
      this.#ws?.send(JSON.stringify(msg));
      return true;
    } catch {
      return false;
    }
  }

  #onMessage(data) {
    let m;
    try {
      m = JSON.parse(typeof data === 'string' ? data : new TextDecoder().decode(data));
    } catch {
      return;
    }
    if (!Array.isArray(m)) return;
    const [type, a, b, c] = m;
    if (type === 'OK') {
      const w = this.#ok.get(a);
      if (w) {
        this.#ok.delete(a);
        w({ ok: b === true, msg: String(c ?? '') });
      }
    } else if (type === 'EVENT') {
      const s = this.#subs.get(a);
      if (s) s.onEvent ? s.onEvent(b) : s.events.push(b);
    } else if (type === 'EOSE') {
      const s = this.#subs.get(a);
      if (s && !s.live) {
        this.#subs.delete(a);
        this.#send(['CLOSE', a]);
        s.done({ eose: true });
      } else if (s) s.onEose?.();
    } else if (type === 'CLOSED') {
      const msg = String(b ?? '');
      this.closedSubs.push({ at: unix(), sub: a, msg });
      const s = this.#subs.get(a);
      if (s) {
        this.#subs.delete(a);
        s.done({ closed: msg });
      }
      this.hooks.onClosed?.(a, msg);
    } else if (type === 'NOTICE') {
      const msg = String(a ?? '');
      this.notices.push({ at: unix(), msg });
      this.hooks.onNotice?.(msg);
    } else if (type === 'AUTH') {
      this.auth++;
    }
  }

  publish(ev, ms = 15000) {
    return new Promise((resolve) => {
      if (!this.#ws) return resolve({ ok: null, msg: 'not connected', ms: 0 });
      const t0 = Date.now();
      const timer = setTimeout(() => {
        if (this.#ok.delete(ev.id)) resolve({ ok: null, msg: `no OK within ${ms} ms`, ms });
      }, ms);
      this.#ok.set(ev.id, (r) => {
        clearTimeout(timer);
        resolve({ ...r, ms: Date.now() - t0 });
      });
      this.#send(['EVENT', ev]);
    });
  }

  query(filter, ms = 20000) {
    return new Promise((resolve) => {
      if (!this.#ws) return resolve({ events: [], eose: false, error: 'not connected', ms: 0 });
      const id = `q${++this.#n}`;
      const t0 = Date.now();
      const s = {
        events: [],
        done: (r) => {
          clearTimeout(timer);
          resolve({ events: s.events, eose: false, ...r, ms: Date.now() - t0 });
        },
      };
      const timer = setTimeout(() => {
        if (this.#subs.delete(id)) {
          this.#send(['CLOSE', id]);
          s.done({ error: `no EOSE within ${ms} ms` });
        }
      }, ms);
      this.#subs.set(id, s);
      this.#send(['REQ', id, filter]);
    });
  }

  // A REQ kept open after EOSE: onEvent gets every event, stored or live. Returns a closer.
  subscribe(filter, onEvent, onEose) {
    const id = `s${++this.#n}`;
    this.#subs.set(id, { live: true, onEvent, onEose, done: () => {} });
    this.#send(['REQ', id, filter]);
    return () => {
      this.#subs.delete(id);
      this.#send(['CLOSE', id]);
    };
  }
}

// NIP-11, read only: software, version, supported NIPs and limits, and the server's clock.
export async function nip11(url) {
  try {
    const res = await fetch(url.replace(/^ws/, 'http'), {
      headers: { Accept: 'application/nostr+json' },
      signal: AbortSignal.timeout(15000),
    });
    const date = Date.parse(res.headers.get('date') ?? '');
    const doc = await res.json().catch(() => ({}));
    return {
      software: doc.software ?? null,
      version: doc.version ?? null,
      supported_nips: doc.supported_nips ?? null,
      limitation: doc.limitation ?? null,
      clock_skew_s: Number.isFinite(date) ? Math.round((Date.now() - date) / 1000) : null,
    };
  } catch (e) {
    return { error: String(e.message ?? e) };
  }
}

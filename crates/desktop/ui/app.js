// NFX desktop page. Bytes come from nfx:// (the node's verified origin); this page only
// plays them. Every DOM update goes through textContent.
const { invoke } = window.__TAURI__.core;
const base = navigator.userAgent.includes('Windows') ? 'http://nfx.localhost' : 'nfx://localhost';
const $ = (id) => document.getElementById(id);
const lines = (s) => s.split('\n').map((x) => x.trim()).filter(Boolean);
let hls = null;
let test = null;
/** The video playing: { a, root, title, play } once watch() resolved it; `play` is the app's
 * number for this play, which every report on it names. */
let playing = null;
/** Counts the watches asked for: a reply to one a later one replaced is dropped. */
let watchSeq = 0;
/** The video the last watch asked for, until its reply: removing it cancels that watch. */
let watchingA = null;

function say(text) {
  $('msg').textContent = text;
}

function report(step, extra = {}) {
  if (test) invoke('report', { line: JSON.stringify({ step, ...extra }) });
}

async function loadSettings() {
  const s = await invoke('settings');
  $('relays').value = s.relays.join('\n');
  $('iroh').value = s.iroh_relays.join('\n');
  $('share').checked = s.share;
  $('cap').value = String(s.cap_gib);
  $('keep-notice').hidden = s.keep_notice_seen;
  $('rating-root').value = s.rating_root;
  $('general').value = s.general_relays.join('\n');
  $('trusted').value = s.rating_trusted.join('\n');
  $('pubkey').textContent = s.pubkey;
}

async function refreshStatus() {
  const rows = await invoke('status');
  const ul = $('status');
  ul.replaceChildren(
    ...rows.map(([a, state]) => {
      const li = document.createElement('li');
      const left = document.createElement('span');
      left.textContent = a;
      const right = document.createElement('span');
      right.textContent = state;
      li.append(left, right);
      return li;
    }),
  );
  return rows;
}

/** Stop the player and forget the video playing. */
function stopPlayer() {
  if (hls) hls.destroy();
  hls = null;
  const v = $('v');
  v.removeAttribute('src');
  v.load();
  playing = null;
}

async function watch(a) {
  const seq = ++watchSeq;
  watchingA = a;
  // The last play ends here, its last count told first: the app deletes its files unless it
  // was kept.
  await sendProgress();
  // Removed meanwhile, or another watch asked for: this one goes no further.
  if (seq !== watchSeq) return;
  stopPlayer();
  say('Resolving the manifest and waiting for a seeder…');
  report('watching', { a });
  let w;
  try {
    w = await invoke('watch', { a });
  } catch (e) {
    if (seq !== watchSeq) return; // a later watch or a removal replaced this one
    watchingA = null;
    throw e;
  }
  // Another watch was asked for meanwhile, or the video removed: this one does not play.
  if (seq !== watchSeq) return;
  watchingA = null;
  $('title').textContent = w.title;
  say(`Playing ${w.video}. Every file is checked against its sha256 before it plays.`);
  report('resolved', { root: w.root, title: w.title });
  playing = { a: w.a, root: w.root, title: w.title, play: w.play };
  Object.assign(track, { played: 0, last: null, sent: 0 });
  refreshHistory().catch(() => {});
  const video = $('v');
  if (!window.Hls || !Hls.isSupported()) throw new Error('MediaSource unavailable');
  // One player at a time: whatever is still attached goes before the next one is made.
  if (hls) hls.destroy();
  // Resume where the history says playback was.
  hls = new Hls(w.resume > 5 ? { startPosition: w.resume } : {});
  hls.on(Hls.Events.MANIFEST_PARSED, (_, d) => {
    report('levels', { levels: d.levels.map((l) => l.height) });
    video.play().catch((e) => report('play-error', { error: String(e) }));
  });
  hls.on(Hls.Events.ERROR, (_, d) => {
    if (d.fatal) {
      say(`Playback error: ${d.details}`);
      report('fatal', { details: d.details });
      if (test) invoke('done', { ok: false });
    }
  });
  hls.loadSource(`${base}/${w.root}/master.m3u8`);
  hls.attachMedia(video);
}

// ---- Keeping and history -------------------------------------------------------------
// The app keeps a video once a minute of it has played (NFX-18 §2.1), so the page counts
// the seconds played, not where playback is: a seek is not watching. `last` marks where
// playback was when it was last counted: set as it starts or resumes, so the time before
// the first `timeupdate` counts, and cleared by a seek, so the jump never does.
const track = { played: 0, last: null, sent: 0 };

/** Count what played since the last mark. With `stop`, playback stops here: no mark. */
function count(stop) {
  const v = $('v');
  if (track.last !== null && !v.seeking) {
    const d = v.currentTime - track.last;
    if (d > 0 && d < 2) track.played += d;
  }
  track.last = stop || v.paused || v.seeking ? null : v.currentTime;
}

/** Tell the app where playback is and how much has played: a promise, settled once it knows. */
function sendProgress() {
  if (!playing) return Promise.resolve();
  const v = $('v');
  track.sent = Date.now();
  // A video watched to its end starts from the beginning next time.
  const position = v.ended ? 0 : v.currentTime;
  const { a, root, play } = playing;
  return invoke('progress', { play, a, root, position, played: track.played }).catch(() => {});
}

$('v').addEventListener('playing', () => {
  track.last = $('v').currentTime;
});
$('v').addEventListener('timeupdate', () => {
  if (!playing) return;
  count(false);
  if (Date.now() - track.sent >= (test ? 1000 : 5000)) sendProgress();
});
$('v').addEventListener('seeking', () => {
  track.last = null;
});
$('v').addEventListener('seeked', () => {
  const v = $('v');
  if (!v.paused) track.last = v.currentTime;
});
// The last stretch counts before the count is sent.
for (const stop of ['pause', 'ended']) {
  $('v').addEventListener(stop, () => {
    if (!playing) return;
    count(true);
    sendProgress();
  });
}

function clock(secs) {
  return `${Math.floor(secs / 60)}:${String(secs % 60).padStart(2, '0')}`;
}

/** The history as last drawn: drawn again only when it changed. */
let historyShown = '';

async function refreshHistory() {
  const items = await invoke('history');
  $('history-empty').hidden = items.length > 0;
  const shown = JSON.stringify(items);
  if (shown === historyShown) return items; // unchanged: the rows, and the focus, stay
  historyShown = shown;
  const list = $('history');
  // A focused Watch or Remove keeps the focus once its row is drawn again.
  const focused = list.contains(document.activeElement) ? document.activeElement : null;
  const refocus = focused && focused.dataset.action ? { a: focused.dataset.a, action: focused.dataset.action } : null;
  list.replaceChildren(
    ...items.map((h) => {
      const li = document.createElement('li');
      li.className = 'hist';
      const info = document.createElement('div');
      info.className = 'info';
      const at = h.position > 0 ? ` · at ${clock(h.position)}` : '';
      info.append(cell('strong', h.title || h.a), cell('div', `${new Date(h.watched_at * 1000).toLocaleString()}${at} · ${h.state}`, 'meta'));
      const again = cell('button', 'Watch');
      again.type = 'button';
      again.dataset.a = h.a;
      again.dataset.action = 'watch';
      again.addEventListener('click', () => {
        $('a').value = h.a;
        watch(h.a).catch((e) => say(String(e)));
      });
      const remove = cell('button', 'Remove', 'secondary');
      remove.type = 'button';
      remove.dataset.a = h.a;
      remove.dataset.action = 'remove';
      remove.title = h.kept ? 'Remove it from the history and delete the copy this app fetched' : 'Remove it from the history';
      remove.addEventListener('click', () => removeVideo(h.a));
      li.append(info, again, remove);
      return li;
    }),
  );
  if (refocus) {
    const same = [...list.querySelectorAll('button')].find((b) => b.dataset.a === refocus.a && b.dataset.action === refocus.action);
    if (same) same.focus();
  }
  return items;
}

async function removeVideo(a) {
  // A watch of it still under way (waiting for the last play's count, or for the app) is
  // over: whatever its reply, nothing of it plays.
  if (watchingA === a) {
    watchSeq += 1;
    watchingA = null;
  }
  if (playing && playing.a === a) {
    stopPlayer();
    $('title').textContent = '';
  }
  try {
    // How many of its files went, and how many stay: those that are not this app's to delete.
    // None of either does not mean that no file of it is here, so nothing is said of one then.
    const { deleted, stay } = await invoke('remove', { a });
    const files = (n) => `${n} file${n === 1 ? '' : 's'}`;
    let said = 'Removed from the history';
    if (deleted > 0) said += `, and ${files(deleted)} of it deleted from this computer`;
    said += '.';
    if (stay > 0) said += ` Still on this computer: ${files(stay)} of it that this app has no record of fetching, or that this node published.`;
    say(said);
  } catch (e) {
    say(String(e));
  }
  refreshHistory().catch(() => {});
}

async function answerNotice(share) {
  try {
    await invoke('answer_keep_notice', { share });
    await loadSettings();
    say(share ? 'Seeding stays on: a video you watch for a minute is kept and seeded.' : 'Seeding is off: nothing is kept or announced.');
  } catch (e) {
    say(String(e));
  }
}
$('notice-keep').addEventListener('click', () => answerNotice(true));
$('notice-off').addEventListener('click', () => answerNotice(false));

// ---- Stats for nerds (nfx #99): where the bytes come from -----------------------------
// Seeders by a short id; their addresses only behind "Show addresses", which is off each
// time the panel opens, is never remembered, and asks the node (nerd_addresses) only while
// it is on. Everything is written with textContent.
const nerd = { timer: null, addresses: [], asking: false, last: null, stats: null };

function fmtBytes(n) {
  if (!Number.isFinite(n) || n < 0) return '–';
  if (n < 1024) return `${n} B`;
  const units = ['KiB', 'MiB', 'GiB', 'TiB'];
  let v = n / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i += 1;
  }
  return `${v.toFixed(v < 10 ? 2 : 1)} ${units[i]}`;
}

function cell(tag, text, cls) {
  const e = document.createElement(tag);
  e.textContent = text;
  if (cls) e.className = cls;
  return e;
}

function elementSample(v) {
  let ahead = 0;
  for (let i = 0; i < v.buffered.length; i += 1) {
    if (v.buffered.start(i) <= v.currentTime + 0.1 && v.currentTime <= v.buffered.end(i)) ahead = v.buffered.end(i) - v.currentTime;
  }
  const q = typeof v.getVideoPlaybackQuality === 'function' ? v.getVideoPlaybackQuality() : null;
  return { width: v.videoWidth, height: v.videoHeight, ahead, dropped: q ? q.droppedVideoFrames : null, frames: q ? q.totalVideoFrames : null };
}

function addressText(r) {
  if (!r || !r.address) return '–';
  if (r.path === 'relay') return `relay ${r.address}`;
  return r.address;
}

/** Fetch the node's numbers for the video playing, then draw. A reply for another video is dropped. */
async function nerdRender() {
  if (!playing) {
    nerd.stats = null;
    nerdDraw();
    return;
  }
  const asked = playing;
  const s = await invoke('nerd_stats', { a: asked.a, root: asked.root });
  if (playing !== asked) return;
  nerd.stats = { video: asked, s };
  nerdDraw();
}

/**
 * Draw from what is held, at once: the switch turning off removes every address here, before
 * any reply. `nerd.last` (what Copy takes) holds addresses only while the switch is on.
 */
function nerdDraw() {
  const status = $('nerd-status');
  const held = nerd.stats;
  if (!held || held.video !== playing) {
    $('nerd-rows').replaceChildren();
    $('nerd-sources').replaceChildren();
    status.textContent = playing ? '' : 'Nothing playing yet.';
    nerd.last = null;
    return;
  }
  const v = held.video;
  const s = held.s;
  const e = elementSample($('v'));
  const level = hls && hls.levels && hls.currentLevel >= 0 ? hls.levels[hls.currentLevel] : null;
  const total = s.peers.reduce((n, p) => n + p.bytes, 0);
  const rows = [
    ['Video', v.title],
    ['Root', `${v.root.slice(0, 16)}…`],
    ['On this node', s.state],
    ['Engine', `hls.js ${window.Hls ? Hls.version : '?'} over nfx:// (this node's verified origin)`],
    ['Resolution', e.width > 0 ? `${e.width}x${e.height}` : '–'],
    ['Rendition', level ? `${level.height}p (${Math.round(level.bitrate / 1000)} kb/s)` : hls && hls.autoLevelEnabled ? 'auto' : '–'],
    ['Bandwidth estimate', hls && hls.bandwidthEstimate > 0 ? `${(hls.bandwidthEstimate / 1e6).toFixed(2)} Mb/s (nfx:// reads)` : '–'],
    ['Buffer health', `${e.ahead.toFixed(1)} s`],
    ['Dropped frames', e.dropped === null ? '–' : `${e.dropped} of ${e.frames ?? 0}`],
    ['Fetched over iroh', `${fmtBytes(total)} from ${s.peers.length} seeder(s); ${s.known} known`],
  ];
  if (s.mesh) rows.push(['Serving browsers', `${s.mesh.open} open, ${s.mesh.opened} since start, ${s.mesh.served} segment requests`]);
  const withAddr = $('nerd-addresses').checked;
  const byPeer = new Map(withAddr ? nerd.addresses.map((r) => [r.peer, r]) : []);
  const head = document.createElement('tr');
  for (const h of ['Source', 'ID', 'Down', 'Blobs', ...(withAddr ? ['Address', 'Path'] : [])]) head.append(cell('th', h));
  const srcRows = s.peers.map((p) => {
    const tr = document.createElement('tr');
    tr.dataset.kind = 'iroh';
    if (!p.open) tr.className = 'closed';
    tr.append(cell('td', 'iroh seeder'), cell('td', p.peer.slice(0, 8)), cell('td', fmtBytes(p.bytes)), cell('td', String(p.blobs)));
    if (withAddr) {
      const r = byPeer.get(p.peer);
      tr.append(cell('td', addressText(r), 'addr'), cell('td', r && r.path !== 'unknown' ? `${r.path}${r.rtt_ms != null ? `, ${r.rtt_ms} ms` : ''}${r.open ? '' : ' (last seen)'}` : '–'));
    }
    return tr;
  });
  $('nerd-rows').replaceChildren(...rows.map(([k, val]) => {
    const tr = document.createElement('tr');
    tr.append(cell('th', k), cell('td', val));
    return tr;
  }));
  $('nerd-sources').replaceChildren(head, ...srcRows);
  status.textContent = s.peers.length === 0 ? 'No seeder has sent this node bytes yet (or every file was already here).' : '';
  nerd.last = {
    stats: Object.fromEntries(rows),
    sources: s.peers.map((p) => {
      const src = { kind: 'iroh', id: p.peer.slice(0, 8), down: p.bytes, blobs: p.blobs, open: p.open };
      const r = byPeer.get(p.peer);
      return r ? { ...src, address: addressText(r), path: r.path } : src;
    }),
  };
  report('nerd', { rows: rows.length, peers: s.peers.length, bytes: total, addresses: withAddr ? nerd.addresses.length : 0 });
}

/** Ask for the seeders' paths, only while the switch is on; a reply after it turned off, or for another video, is dropped. */
function nerdAsk() {
  if (!$('nerd-addresses').checked || nerd.asking || !playing) return;
  nerd.asking = true;
  const asked = playing;
  invoke('nerd_addresses', { root: asked.root })
    .then((a) => {
      if ($('nerd-addresses').checked && playing === asked) {
        nerd.addresses = a;
        nerdDraw();
      }
    })
    .catch(() => {
      nerd.addresses = [];
    })
    .finally(() => {
      nerd.asking = false;
    });
}

function nerdTick() {
  nerdRender().catch((e) => {
    $('nerd-status').textContent = String(e);
  });
  nerdAsk();
}

/** Addresses off: forget them and redraw now, so neither the page nor Copy holds one. */
function nerdForgetAddresses() {
  $('nerd-addresses').checked = false;
  nerd.addresses = [];
  $('nerd-banner').hidden = true;
  nerdDraw();
}

function nerdOpen() {
  $('nerd-menu').hidden = true;
  nerdForgetAddresses();
  $('nerd').hidden = false;
  $('nerd-toggle').setAttribute('aria-pressed', 'true');
  nerdTick();
  if (nerd.timer === null) nerd.timer = setInterval(nerdTick, 1000);
}

function nerdClose() {
  $('nerd').hidden = true;
  nerdForgetAddresses();
  $('nerd-toggle').setAttribute('aria-pressed', 'false');
  if (nerd.timer !== null) clearInterval(nerd.timer);
  nerd.timer = null;
}

function nerdToggle() {
  if ($('nerd').hidden) nerdOpen();
  else nerdClose();
}

$('nerd-toggle').addEventListener('click', nerdToggle);
$('nerd-close').addEventListener('click', nerdClose);
$('nerd-item').addEventListener('click', nerdOpen);
$('nerd-addresses').addEventListener('change', () => {
  if (!$('nerd-addresses').checked) {
    nerdForgetAddresses();
    return;
  }
  nerd.addresses = [];
  $('nerd-banner').hidden = false;
  nerdDraw();
  nerdAsk();
});
$('nerd-copy').addEventListener('click', () => {
  // Addresses go with it only while the switch is on (nerd.last never holds them otherwise).
  const last = nerd.last ?? {};
  const shown = $('nerd-addresses').checked;
  const out = shown || !last.sources ? last : { ...last, sources: last.sources.map(({ address: _a, path: _p, ...rest }) => rest) };
  const text = JSON.stringify(out, null, 2);
  navigator.clipboard.writeText(text).then(
    () => {
      $('nerd-status').textContent = $('nerd-addresses').checked ? 'Copied, with addresses.' : 'Copied (no addresses).';
    },
    () => {
      $('nerd-status').textContent = 'Copy failed: the clipboard was refused.';
    },
  );
});
$('v').addEventListener('contextmenu', (e) => {
  e.preventDefault();
  const box = $('stage').getBoundingClientRect();
  const menu = $('nerd-menu');
  menu.style.left = `${Math.max(0, e.clientX - box.left)}px`;
  menu.style.top = `${Math.max(0, e.clientY - box.top)}px`;
  menu.hidden = false;
  $('nerd-item').focus();
});
document.addEventListener('click', (e) => {
  const menu = $('nerd-menu');
  if (!menu.hidden && !menu.contains(e.target)) menu.hidden = true;
});
document.addEventListener('keydown', (e) => {
  const t = e.target;
  // A checkbox or a button is not text: `n` still toggles the panel from there.
  const notText = ['checkbox', 'radio', 'range', 'button', 'submit', 'reset', 'color', 'file'];
  const typing = t && ((t.tagName === 'INPUT' && !notText.includes(t.type)) || t.tagName === 'TEXTAREA' || t.tagName === 'SELECT' || t.isContentEditable);
  if (e.key === 'Escape') {
    if (!$('nerd-menu').hidden) $('nerd-menu').hidden = true;
    else if (!$('nerd').hidden) nerdClose();
    return;
  }
  if (typing || e.ctrlKey || e.altKey || e.metaKey) return;
  if (e.key === 'n' || e.key === 'N') {
    e.preventDefault();
    nerdToggle();
  }
});

$('play').addEventListener('click', () => watch($('a').value.trim()).catch((e) => say(String(e))));
$('save').addEventListener('click', async () => {
  const cap = Number($('cap').value);
  if (!Number.isInteger(cap) || cap < 1) {
    say('Space for kept videos: a whole number of GiB, 1 or more.');
    return;
  }
  try {
    await invoke('save_settings', {
      form: {
        relays: lines($('relays').value),
        iroh_relays: lines($('iroh').value),
        share: $('share').checked,
        cap_gib: cap,
        rating_root: $('rating-root').value.trim(),
        rating_trusted: lines($('trusted').value),
        general_relays: lines($('general').value),
      },
    });
    say('Node restarted with the new settings.');
    refreshHistory().catch(() => {});
  } catch (e) {
    say(String(e));
  }
});

(async () => {
  await loadSettings();
  refreshHistory().catch(() => {});
  setInterval(() => refreshStatus().catch(() => {}), 2000);
  setInterval(() => refreshHistory().catch(() => {}), 5000);
  test = await invoke('test_config');
  if (!test) return;
  // Test mode: play the address, then wait until playback passes 3 s and the node has
  // kept the video, fetched it whole and seeds it (sharing on), or only serves it (sharing
  // off). The history must say the same.
  const video = $('v');
  $('a').value = test.a;
  try {
    await watch(test.a);
  } catch (e) {
    report('error', { error: String(e) });
    invoke('done', { ok: false });
    return;
  }
  const deadline = Date.now() + 150_000;
  const tick = setInterval(async () => {
    const rows = await refreshStatus().catch(() => []);
    const state = rows.find(([a]) => a === test.a)?.[1] ?? '';
    const settled = test.share ? state.startsWith('seeding') : state === 'serving';
    if (video.currentTime > 3 && settled) {
      clearInterval(tick);
      report(test.share ? 'played-and-seeding' : 'played-not-shared', { t: Math.round(video.currentTime * 10) / 10, state });
      const items = await refreshHistory().catch(() => []);
      const item = items.find((h) => h.a === playing.a);
      const historyOk = Boolean(item && item.kept === test.share);
      report('history', { kept: item ? item.kept : null, state: item ? item.state : null });
      // Stats for nerds: the seeder the bytes came from, then its address behind the switch.
      let ok = false;
      try {
        nerdOpen();
        await nerdRender();
        const peers = nerd.last ? nerd.last.sources : [];
        $('nerd-addresses').checked = true;
        $('nerd-addresses').dispatchEvent(new Event('change'));
        const routes = await invoke('nerd_addresses', { root: playing.root });
        const row = peers.find((p) => p.down > 0);
        const route = row && routes.find((r) => r.peer.startsWith(row.id));
        ok = historyOk && Boolean(row && route && route.address && route.path !== 'unknown');
        report('nerd-check', { peers: peers.length, bytes: row ? row.down : 0, path: route ? route.path : null, addressShown: Boolean(route && route.address) });
        nerdClose();
      } catch (e) {
        report('nerd-error', { error: String(e) });
      }
      invoke('done', { ok });
    } else if (Date.now() > deadline) {
      clearInterval(tick);
      report('timeout', { t: video.currentTime, rows });
      invoke('done', { ok: false });
    }
  }, 1000);
})();

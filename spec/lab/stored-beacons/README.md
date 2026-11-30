# Stored beacons: relay measurements M1 and M3

The harness behind the measurements that decision record 0115
(`docs/decisions/0115-stored-beacons.md`) gates its adoption on, in "What relays do that this
cannot assume". It needs Node 22 or later and nothing else: the global `WebSocket`, and
`node:crypto` for BIP340 signatures (`lab.mjs`, checked against BIP340's test vector 0 at
every start).

| File | What it is |
|---|---|
| `lab.mjs` | keys, events, the lab beacon content, a relay client, NIP-11 |
| `m1.sh` | M1: builds four relays in a disposable VM, starts them on loopback, runs `m1.mjs`, then rehearses `m3.mjs` against them |
| `m1.mjs` | M1's checks, against any relays given on the command line |
| `reads.mjs` | read only: do filtered and unfiltered `REQ`s for kind 20464 agree, side by side, on M3's relays |
| `m3.mjs` | M3: the public run, within the maintainer's bounds |

Every record is kind 30464 as 0115 §2 shapes it, in the namespace `nfx:lab-stored-beacons:1`,
which no client reads. The content follows NFX-03 §4 and names nothing real: documentation
addresses (203.0.113.0/24, 2001:db8::/32), `.invalid` hosts, a random node id, and tickets
that are random text. Keys are made in memory, never printed or written, and forgotten when
the run ends; only public keys are printed.

## M1, lab

Run it as root in a disposable Debian VM with network access (to fetch packages and the relay
sources), never on a workstation:

```sh
bash spec/lab/stored-beacons/m1.sh
```

It builds strfry at release 1.1.3 and at master, nostr-rs-relay 0.9.0, and nfxd from the
checkout (its embedded relay, `--embed-relay`), starts each on `127.0.0.1` with its default
configuration but for the port and data directory, and checks each at once:

- **replace:** a record with `d` = `a` is stored, a newer one replaces it, an older one is
  refused; 0115 §5's two reader filters (`since`, `authors`) return it; a live subscriber is
  sent a record written after EOSE.
- **expired:** a record whose `expiration` has passed is refused on write.
- **lapse:** a record that expires 5 s after it is written, polled every second: how long a
  fresh `REQ` still returns it after its expiration.
- **big:** a record of 16 KiB.
- **ephemeral:** kind-20464 beacons with a TTL of 120 s (NFX-03's maximum) and of 900 s:
  up to what age a new `REQ` returns them.
- **flood:** the creator's record for one `a`, then 10,000 records for it from fresh keys
  (`M1_FLOOD` changes the number): whether 0115 §5's `authors` filter still returns the
  creator's record, how fast, and how many a filter without it returns.

Each result is one line, `M1 <relay> <check> <json>`, and a summary follows. A relay that does
not build or start, and a check that throws, fail the run: read the `result:` line at the end
(`4 of 4 relays measured`), not only the exit status. `m1.mjs` runs
against any relay URLs, `node m1.mjs <name>=<ws url>...`, so another implementation can be
added without the build script.

## M3, public relays

Writes to public relays need the maintainer's go (0115, "Decisions", item 5). The run is
bounded in the code:

- relays: `relay.primal.net`, `relay.ditto.pub`, `relay.damus.io`, `nos.lol`, `nostr.mom`,
  `offchain.pub`, `relay.nostr.net`, `relay.snort.social`, and no other; kind 30464 only;
- 588 events per relay, refused past 600 (`node m3.mjs --plan` prints the counts);
- on each relay, writing stops at its first refusal: an `OK false`, no `OK` within 15 s, a
  `CLOSED`, a `NOTICE`, or a disconnect (a `CLOSED` or a rate-limit `NOTICE` stops reading
  too). The other relays carry on;
- before the first write it reads every relay, by namespace and by kind alone, and stops if
  any already holds a record in the namespace (an earlier run's). A relay that does not
  answer the read by namespace completely gets no writes. `--not-after <unix time>` refuses to start writing later than
  that, so a job that is retried late writes nothing;
- no NIP-09 deletion: each `d`'s last write is an L = 60 replacement (0115 §4).

The schedule, in seconds from the first write (46 minutes):

| From | To | What |
|---|---|---|
| 0 | 242 | one record, L = 120, replaced once at 2 s; one-shot `REQ`s every 10 s, then every 5 s from 100 s to 240 s, through its expiry; then an L = 60 replacement |
| 250 | 2050 | 64 lab videos, each republished every 300 s with L = 600: 12.8 writes a minute |
| 2050 | 2650 | the same 64 at 20 writes a minute; each video's last write in this phase, the final 64, is its L = 60 replacement |
| 2650 | 2782 | one 16 KiB record, L = 60, then the last polls |

After each round it asks every relay by `authors`, by `#n`, by `#d` (8 at a time) and, for one
video, by 0115 §5's two reader filters, all at the same time on one connection. It checks one
record per `d`, the newest one the relay had accepted before the `REQ`, whether expired records
come back, and whether the filters agree: one filter's empty answer is never read alone. The
probe's polls ask by `#d`, `authors` and `#n` the same way. The number of events sent to each
relay is printed every 30 s and on SIGTERM, so a run that dies still says what it wrote. The stop writes sit inside the 20-a-minute phase because the bound of about 600
events a relay leaves no room for 64 more after it.

```sh
node spec/lab/stored-beacons/m3.mjs --go --not-after $(( $(date +%s) + 600 ))
```

Run it in a VM with steady network access for about 50 minutes, not from a workstation, and
never twice: the pre-check stops a second run while the first one's records are still held,
but a relay that has already purged them cannot tell. Never let a job runner retry it.

`node reads.mjs` publishes nothing. It can run at any time.

`m3.mjs --lab ws://127.0.0.1:<port>,... --speed 30` runs the same code against loopback relays
30 times faster; `m1.sh` does that after M1 as a rehearsal. Its timings mean nothing; its
counts, stop rules and polls do.

#!/usr/bin/env python3
"""NFX test-vector generator/verifier (NFX-11 §7).

Regenerates every vector deterministically:
  - keys derived from published seed phrases (NOT secure; never reuse)
  - fixed timestamps
  - BIP340 signatures with aux_rand = 32 zero bytes

Usage:
  python3 generate.py            # (re)write vectors
  python3 generate.py --verify   # recompute and compare against the files on disk

Requires: coincurve, pynacl and blake3 (pip install coincurve pynacl blake3). No network
access.
"""

import argparse
import base64
import copy
import hashlib
import ipaddress
import json
import sys
from pathlib import Path

import blake3

import nacl.bindings as sodium
import nacl.exceptions
from coincurve import PrivateKey, PublicKey

HERE = Path(__file__).resolve().parent

CREATED_AT = 1_790_000_000  # fixed; exact date is irrelevant
NAMESPACE = "nfx:mainnet:1"
VIDEO_ID = "salt-flats-dusk"
TTL = 120
MAX_SAFE_INT = 2**53 - 1

from pay1 import pay1_vectors  # noqa: E402  (pinned with the money code: crates/ci/check-locked.sh)
from ratings import ratings_vectors  # noqa: E402  (NFX-16)
from meshsig import meshsig_vectors  # noqa: E402  (NFX-10 §6)
from stunad import stunad_vectors  # noqa: E402  (NFX-10 §1, STUN servers named over Nostr)
from lookup import lookup_vectors  # noqa: E402  (NFX-17)
from filechan import filechan_vectors  # noqa: E402  (NFX-10 §6.10)
from playlists import hidden_playlist_vectors, playlist_vectors  # noqa: E402  (NFX-05 §3.1)


def uvarint(n: int) -> bytes:
    """Unsigned LEB128, postcard's integer encoding."""
    out = bytearray()
    while True:
        byte, n = n & 0x7F, n >> 7
        out.append(byte | (0x80 if n else 0))
        if not n:
            return bytes(out)


def blob_ticket(endpoint_id: bytes, relay_url: str | None, direct: list[str], fmt: int,
                hash32: bytes) -> tuple[str, bytes]:
    """NFX-06 §2 ticket string: an iroh-blobs 0.103 BlobTicket, encoded independently of
    iroh from the documented layout (the Rust vector test decodes and re-encodes it with
    iroh itself).

    bytes = 0x00 (variant 0) || endpoint_id[32] || relay (0x00 | 0x01 uvarint(len) utf8)
            || uvarint(n) || n x (0x00 ipv4[4] | 0x01 ipv6[16]) uvarint(port)
            || uvarint(format: 0 raw, 1 hash_seq) || hash[32]
    string = "blob" || lowercase(base32(bytes), RFC 4648, no padding)
    Direct addresses are sorted (IPv4 before IPv6, then address, then port) and unique.
    """
    assert len(endpoint_id) == 32 and len(hash32) == 32
    b = bytearray(uvarint(0))
    b += endpoint_id
    if relay_url is None:
        b += b"\x00"
    else:
        u = relay_url.encode()
        b += b"\x01" + uvarint(len(u)) + u
    addrs = []
    for a in direct:
        host, port = a.rsplit(":", 1)
        ip = ipaddress.ip_address(host.strip("[]"))
        addrs.append((ip.version, ip.packed, int(port)))
    addrs = sorted(set(addrs))
    b += uvarint(len(addrs))
    for version, packed, port in addrs:
        b += uvarint(0 if version == 4 else 1) + packed + uvarint(port)
    b += uvarint(fmt)
    b += hash32
    raw = bytes(b)
    return "blob" + base64.b32encode(raw).decode().rstrip("=").lower(), raw


def keypair(seed: str) -> PrivateKey:
    secret = hashlib.sha256(seed.encode()).digest()
    return PrivateKey(secret)


def schnorr_id_pubkey(pk: PrivateKey):
    """Nostr pubkey (x-only hex)."""
    return pk.public_key.format(compressed=True)[1:].hex()


def nostr_event(sk: PrivateKey, kind: int, tags: list, content: str, created_at: int):
    pubkey = schnorr_id_pubkey(sk)
    ser = json.dumps([0, pubkey, created_at, kind, tags, content],
                     separators=(",", ":"), ensure_ascii=False).encode()
    event_id = hashlib.sha256(ser).digest()
    sig = sk.sign_schnorr(event_id, aux_randomness=bytes(32))
    return {
        "id": event_id.hex(),
        "pubkey": pubkey,
        "created_at": created_at,
        "kind": kind,
        "tags": tags,
        "content": content,
        "sig": sig.hex(),
    }


def sha256(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


# ---- canon (NFX-11 §9): the reference implementation ----

class NonCanonical(ValueError):
    pass


def _reject_float(text):
    raise NonCanonical(f"non-integer number {text!r}")


def _checked_int(text):
    if text == "-0":
        raise NonCanonical("-0")
    value = int(text)
    if not -MAX_SAFE_INT <= value <= MAX_SAFE_INT:
        raise NonCanonical(f"integer out of range {text}")
    return value


def _reject_constant(text):
    raise NonCanonical(f"non-JSON constant {text}")


def _no_duplicates(pairs):
    out = {}
    for key, value in pairs:
        if key in out:
            raise NonCanonical(f"duplicate key {key!r}")
        out[key] = value
    return out


def canon_loads(text: str):
    """Parse received JSON text under the canon rules (reject, never normalize)."""
    return json.loads(text, object_pairs_hook=_no_duplicates, parse_float=_reject_float,
                      parse_int=_checked_int, parse_constant=_reject_constant)


def canon(value) -> bytes:
    def check(v):
        if isinstance(v, bool) or v is None or isinstance(v, str):
            return
        if isinstance(v, int):
            if not -MAX_SAFE_INT <= v <= MAX_SAFE_INT:
                raise NonCanonical("integer out of range")
            return
        if isinstance(v, float):
            raise NonCanonical("float")
        if isinstance(v, list):
            for item in v:
                check(item)
            return
        if isinstance(v, dict):
            for item in v.values():
                check(item)
            return
        raise NonCanonical(f"unsupported type {type(v)}")

    check(value)
    try:
        return json.dumps(value, sort_keys=True, separators=(",", ":"),
                          ensure_ascii=False, allow_nan=False).encode("utf-8")
    except UnicodeEncodeError as e:  # lone surrogate
        raise NonCanonical("lone surrogate") from e


def sign_canon(sk: PrivateKey, body: dict) -> tuple[bytes, bytes, str]:
    text = canon(body)
    digest = hashlib.sha256(text).digest()
    return text, digest, sk.sign_schnorr(digest, aux_randomness=bytes(32)).hex()


def render_hashlist(hashlist: dict) -> bytes:
    return json.dumps(hashlist, indent=2, ensure_ascii=False).encode() + b"\n"


def main() -> int:
    # pay/1's nesting vectors go 2000 levels deep, past the default recursion limit of
    # json's encoder on Python 3.11 (the CI image's); 3.12 passed only by accident.
    sys.setrecursionlimit(max(sys.getrecursionlimit(), 10_000))
    ap = argparse.ArgumentParser()
    ap.add_argument("--verify", action="store_true")
    args = ap.parse_args()

    creator = keypair("nfx-test-vector/creator")
    seeder = keypair("nfx-test-vector/seeder")
    cashu = keypair("nfx-test-vector/cashu")  # stands in for the creator's P2PK wallet key
    secrets = {
        "creator": hashlib.sha256(b"nfx-test-vector/creator").hexdigest(),
        "seeder": hashlib.sha256(b"nfx-test-vector/seeder").hexdigest(),
        "cashu": hashlib.sha256(b"nfx-test-vector/cashu").hexdigest(),
    }
    video = f"{NAMESPACE}:{VIDEO_ID}"

    # ---- 1. Fabricate tiny "media" files and hash them (roles per NFX-05 §2) ----
    fabricated = {
        "init-720.mp4": b"NFX-VECTOR init segment bytes (not a real fMP4 init)\n",
        "seg-0": b"NFX-VECTOR segment 0 bytes\n",
        "seg-1": b"NFX-VECTOR segment 1 bytes\n",
        "seg-2": b"NFX-VECTOR segment 2 bytes\n",
        "thumb.jpg": b"NFX-VECTOR thumbnail bytes\n",
    }
    fhash = {name: sha256(data) for name, data in fabricated.items()}

    # ---- 2. Playlists with hash-named URIs (NFX-05 §3) ----
    r720 = (
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n"
        '#EXT-X-MAP:URI="' + fhash["init-720.mp4"] + '.mp4"\n'
        "#EXT-X-INDEPENDENT-SEGMENTS\n"
        "#EXTINF:2.000,\n" + fhash["seg-0"] + ".m4s\n"
        "#EXTINF:2.000,\n" + fhash["seg-1"] + ".m4s\n"
        "#EXTINF:2.000,\n" + fhash["seg-2"] + ".m4s\n"
        "#EXT-X-ENDLIST\n"
    ).encode()
    master = (
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-INDEPENDENT-SEGMENTS\n"
        '#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,'
        'CODECS="avc1.64001f,mp4a.40.2"\n' + sha256(r720) + ".m3u8\n"
    ).encode()

    files = [
        {"name": "master.m3u8", "role": "playlist-master", "sha256": sha256(master), "size": len(master)},
        {"name": "r720.m3u8", "role": "playlist", "sha256": sha256(r720), "size": len(r720)},
        {"name": "init-720.mp4", "role": "init", "sha256": fhash["init-720.mp4"], "size": len(fabricated["init-720.mp4"])},
        {"name": "seg0.m4s", "role": "segment", "sha256": fhash["seg-0"], "size": len(fabricated["seg-0"]), "dur_ms": 2000},
        {"name": "seg1.m4s", "role": "segment", "sha256": fhash["seg-1"], "size": len(fabricated["seg-1"]), "dur_ms": 2000},
        {"name": "seg2.m4s", "role": "segment", "sha256": fhash["seg-2"], "size": len(fabricated["seg-2"]), "dur_ms": 2000},
        {"name": "thumb.jpg", "role": "thumb", "sha256": fhash["thumb.jpg"], "size": len(fabricated["thumb.jpg"])},
    ]
    hashlist = {
        "v": 1,
        "video": video,
        "files": files,
        "renditions": [{
            "id": "720p", "playlist": "r720.m3u8", "bandwidth": 2_500_000,
            "codecs": "avc1.64001f,mp4a.40.2", "resolution": "1280x720",
        }],
    }
    hashlist_bytes = render_hashlist(hashlist)
    root = sha256(hashlist_bytes)

    # ---- 3. Manifest event (NFX-02), licensed mode, signed by the creator ----
    manifest_tags = [
        ["d", video],
        ["n", NAMESPACE],
        ["title", "Salt Flats at Dusk"],
        ["published_at", str(CREATED_AT)],
        ["license", "licensed"],
        ["root", root],
        ["segs", str(len(files))],
        ["duration", "6"],
        ["thumb", fhash["thumb.jpg"], "image/jpeg"],
        ["key_price", "200"],
        ["split", "5000"],
        ["mint", "https://mint.example"],
        ["cashu_key", cashu.public_key.format(compressed=True).hex()],
        ["free_seeder", schnorr_id_pubkey(seeder)],
        ["t", "travel"],
        ["alt", "Drone footage over salt flats at sunset, 6 seconds."],
    ]
    manifest_content = "A walk through the salt flats at dusk."
    manifest = nostr_event(creator, 38504, manifest_tags, manifest_content, CREATED_AT)
    a_tag = f"38504:{manifest['pubkey']}:{video}"

    # ---- 3b. Open-mode manifest: the NFX-02 §6 delisting update of the same video ----
    open_tags = [
        ["d", video],
        ["n", NAMESPACE],
        ["title", "Salt Flats at Dusk"],
        ["published_at", str(CREATED_AT)],
        ["license", "open"],
        ["root", root],
        ["segs", str(len(files))],
        ["duration", "6"],
        ["price_hint", "0"],
        ["t", "travel"],
        ["x-future-tag", "readers ignore tags they do not know (NFX-01 §4)"],
    ]
    manifest_open = nostr_event(creator, 38504, open_tags, manifest_content, CREATED_AT + 3600)

    # ---- 3c. Signed manifests that every L1 reader MUST reject (NFX-02 §4) ----
    def with_tags(mutate):
        tags = copy.deepcopy(manifest_tags)
        mutate(tags)
        return tags

    def set_tag(name, *values):
        def m(tags):
            for t in tags:
                if t[0] == name:
                    t[1:] = list(values)
        return m

    def drop_tag(name):
        def m(tags):
            tags[:] = [t for t in tags if t[0] != name]
        return m

    def add_tag(*tag):
        def m(tags):
            tags.append(list(tag))
        return m

    def chain(*ms):
        def m(tags):
            for f in ms:
                f(tags)
        return m

    not_on_curve = "02" + "00" * 32
    try:
        PublicKey(bytes.fromhex(not_on_curve))
        raise SystemExit("vector bug: x=0 unexpectedly on the curve")
    except ValueError:
        pass

    tag_cases = [
        ("n-d-mismatch", "n names testnet, d names mainnet", set_tag("n", "nfx:testnet:1")),
        ("two-n-tags", "exactly one n tag (NFX-01 §3)", add_tag("n", "nfx:testnet:1")),
        ("no-n-tag", "n tag required", drop_tag("n")),
        ("void-token-nutflix", "nutflix:* namespaces are void (NFX-01 §2)",
         chain(set_tag("d", f"nutflix:mainnet:1:{VIDEO_ID}"), set_tag("n", "nutflix:mainnet:1"))),
        ("specver-leading-zero", "specver has no leading zeros",
         chain(set_tag("d", f"nfx:mainnet:01:{VIDEO_ID}"), set_tag("n", "nfx:mainnet:01"))),
        ("video-id-too-short", "video-id is 7..63 chars", set_tag("d", f"{NAMESPACE}:abcdef")),
        ("video-id-uppercase", "video-id is lowercase", set_tag("d", f"{NAMESPACE}:Salt-flats-dusk")),
        ("duplicate-root", "single-valued tags at most once (NFX-02 §3)", add_tag("root", "00" * 32)),
        ("duplicate-title", "single-valued tags at most once (NFX-02 §3)", add_tag("title", "Another title")),
        ("missing-root", "root required", drop_tag("root")),
        ("missing-title", "title required", drop_tag("title")),
        ("root-uppercase-hex", "root is 64 lowercase hex", set_tag("root", root.upper())),
        ("segs-zero", "segs >= 1", set_tag("segs", "0")),
        ("integer-leading-zero", "integer grammar (NFX-02 §3)", set_tag("split", "05000")),
        ("integer-plus-sign", "integer grammar (NFX-02 §3)", set_tag("key_price", "+200")),
        ("integer-overflow", "integer <= 2^64-1", set_tag("published_at", "18446744073709551616")),
        ("split-out-of-range", "split in [0,10000]", set_tag("split", "10001")),
        ("license-unknown-value", "license is open|licensed", set_tag("license", "free")),
        ("licensed-missing-mint", "licensed requires exactly one mint", drop_tag("mint")),
        ("licensed-two-mints", "licensed requires exactly one mint", add_tag("mint", "https://mint2.example")),
        ("mint-not-https", "mint is an https URL", set_tag("mint", "http://mint.example")),
        ("mint-userinfo", "mint URL has no userinfo", set_tag("mint", "https://mint.example@evil.example")),
        ("licensed-missing-cashu-key", "cashu_key required when licensed", drop_tag("cashu_key")),
        ("cashu-key-not-on-curve", "cashu_key is a valid compressed point", set_tag("cashu_key", not_on_curve)),
        ("cashu-key-bad-prefix", "cashu_key is a valid compressed point",
         set_tag("cashu_key", "04" + cashu.public_key.format(compressed=True).hex()[2:])),
        ("licensed-with-price-hint", "price_hint prohibited when licensed", add_tag("price_hint", "1")),
        ("open-with-key-price", "licensed-only tags prohibited when open", set_tag("license", "open")),
        ("thumb-bad-hash", "thumb is 64 lowercase hex + mime", set_tag("thumb", "abc", "image/jpeg")),
        ("thumb-missing-mime", "thumb is 64 lowercase hex + mime", set_tag("thumb", fhash["thumb.jpg"])),
        ("free-seeder-bad-hex", "free_seeder is 64 lowercase hex", set_tag("free_seeder", "npub1notallowed")),
    ]
    invalid = []
    for name, reason, mutate in tag_cases:
        invalid.append({"name": name, "reason": reason,
                        "event": nostr_event(creator, 38504, with_tags(mutate), manifest_content, CREATED_AT)})
    invalid.append({"name": "wrong-kind", "reason": "kind must be 38504",
                    "event": nostr_event(creator, 38505, manifest_tags, manifest_content, CREATED_AT)})
    bad_sig = copy.deepcopy(manifest)
    bad_sig["sig"] = bad_sig["sig"][:-1] + ("0" if bad_sig["sig"][-1] != "0" else "1")
    invalid.append({"name": "bad-signature", "reason": "sig must verify (BIP-340)", "event": bad_sig})
    id_mismatch = copy.deepcopy(manifest)
    id_mismatch["content"] = manifest_content + " (edited after signing)"
    invalid.append({"name": "id-mismatch", "reason": "id must equal the NIP-01 serialization hash",
                    "event": id_mismatch})

    # ---- 3b. iroh collections and tickets (NFX-06 §2) ----
    # The seeder's iroh identity is an ed25519 key; its public key is the endpoint id.
    iroh_seed = hashlib.sha256(b"nfx-test-vector/iroh-node").digest()
    iroh_pk, _ = sodium.crypto_sign_seed_keypair(iroh_seed)
    relay_url = "https://iroh-relay.example/"
    direct = ["203.0.113.10:11204"]
    by_name = {"master.m3u8": master, "r720.m3u8": r720, "init-720.mp4": fabricated["init-720.mp4"],
               "seg0.m4s": fabricated["seg-0"], "seg1.m4s": fabricated["seg-1"],
               "seg2.m4s": fabricated["seg-2"], "thumb.jpg": fabricated["thumb.jpg"]}
    meta_names = ["(hash list)"] + [f["name"] for f in files if f["role"] not in ("init", "segment")]
    r720_names = ["init-720.mp4", "seg0.m4s", "seg1.m4s", "seg2.m4s"]  # init, then playlist order

    def collection(names: list[str]) -> dict:
        members = []
        for n in names:
            data = hashlist_bytes if n == "(hash list)" else by_name[n]
            members.append({"file": n, "sha256": sha256(data), "blake3": blake3.blake3(data).hexdigest()})
        seq = b"".join(bytes.fromhex(m["blake3"]) for m in members)
        return {"members": members, "hash_seq": seq.hex(), "blake3": blake3.blake3(seq).hexdigest()}

    collections = {"meta": collection(meta_names), "720p": collection(r720_names)}
    tickets = {}
    for cid, col in collections.items():
        text, raw = blob_ticket(iroh_pk, relay_url, direct, 1, bytes.fromhex(col["blake3"]))
        tickets[cid] = {"string": text, "bytes": raw.hex(), "format": "hash_seq", "hash": col["blake3"]}

    # ---- 4. Beacon event (NFX-03), signed by the seeder ----
    beacon_content = {
        "v": 1,
        "video": video,
        "endpoints": [
            {
                "t": "iroh",
                "node": iroh_pk.hex(),
                "relay": relay_url,
                "addrs": direct,
                "tickets": {"720p": tickets["720p"]["string"], "meta": tickets["meta"]["string"]},
            },
            {"t": "https", "url": "https://seed.example/nfx"},
            {"t": "webrtc", "tracker_urls": ["wss://tracker.example/announce"], "renditions": ["720p"]},
            {"t": "hyper", "drive": sha256(b"nfx-test-vector/hyperdrive-key")},
        ],
        "chunks": "all",
        "price_hint": 1,
        "accepts_mints": ["https://mint.example"],
        "free": False,
    }
    beacon_tags = [
        ["n", NAMESPACE],
        ["a", a_tag],
        ["expiration", str(CREATED_AT + TTL)],
    ]
    beacon = nostr_event(seeder, 20464, beacon_tags,
                         json.dumps(beacon_content, separators=(",", ":")), CREATED_AT)

    # ---- 4b. Signed beacons that MUST be rejected (NFX-03 §§1,4) ----
    now = CREATED_AT + 30

    def beacon_case(name, reason, tags=None, content=None, created_at=CREATED_AT):
        return {"name": name, "reason": reason,
                "event": nostr_event(seeder, 20464, tags if tags is not None else beacon_tags,
                                     content if content is not None else json.dumps(beacon_content, separators=(",", ":")),
                                     created_at)}

    def content_with(**changes):
        c = copy.deepcopy(beacon_content)
        c.update(changes)
        return json.dumps(c, separators=(",", ":"))

    beacon_invalid = [
        beacon_case("ttl-too-long", "expiration - created_at in [60,120]",
                    tags=[["n", NAMESPACE], ["a", a_tag], ["expiration", str(CREATED_AT + 121)]]),
        beacon_case("ttl-too-short", "expiration - created_at in [60,120]",
                    tags=[["n", NAMESPACE], ["a", a_tag], ["expiration", str(CREATED_AT + 59)]]),
        beacon_case("missing-expiration", "expiration required",
                    tags=[["n", NAMESPACE], ["a", a_tag]]),
        beacon_case("two-n-tags", "exactly one n tag",
                    tags=[["n", NAMESPACE], ["n", "nfx:testnet:1"], ["a", a_tag], ["expiration", str(CREATED_AT + TTL)]]),
        beacon_case("a-namespace-mismatch", "a names a different network than n",
                    tags=[["n", NAMESPACE], ["a", a_tag.replace(NAMESPACE, "nfx:testnet:1")],
                          ["expiration", str(CREATED_AT + TTL)]]),
        beacon_case("a-wrong-kind", "a must address a kind-38504 manifest",
                    tags=[["n", NAMESPACE], ["a", "30023" + a_tag[5:]], ["expiration", str(CREATED_AT + TTL)]]),
        beacon_case("video-mismatch", "content.video must equal the a tag's d",
                    content=content_with(video=f"{NAMESPACE}:another-video")),
        beacon_case("paying-without-mints", "accepts_mints is required unless free (NFX-03 §4)",
                    content=json.dumps({k: v for k, v in beacon_content.items() if k != "accepts_mints"},
                                       separators=(",", ":"))),
        beacon_case("paying-empty-mints", "accepts_mints is non-empty unless free (NFX-03 §4)",
                    content=content_with(accepts_mints=[])),
        beacon_case("no-endpoints", "at least one endpoint", content=content_with(endpoints=[])),
        beacon_case("chunks-missing", "chunks is required", content=json.dumps(
            {k: v for k, v in beacon_content.items() if k != "chunks"}, separators=(",", ":"))),
        beacon_case("content-not-json", "content is JSON", content="not json"),
        beacon_case("created-at-skew", "created_at within ±15 min of now", created_at=now - 16 * 60,
                    tags=[["n", NAMESPACE], ["a", a_tag], ["expiration", str(now - 16 * 60 + TTL)]]),
    ]
    only_unknown = copy.deepcopy(beacon_content)
    only_unknown["endpoints"] = [{"t": "carrier-pigeon", "loft": "north"}]
    beacon_unknown_only = nostr_event(seeder, 20464, beacon_tags,
                                      json.dumps(only_unknown, separators=(",", ":")), CREATED_AT)

    # ---- 5. Hash lists and playlists that MUST be rejected (NFX-03 §4, NFX-05 §§2-3) ----
    def hashlist_case(name, reason, mutate, root_override=None, segs=len(files)):
        h = copy.deepcopy(hashlist)
        mutate(h)
        b = render_hashlist(h)
        return {"name": name, "reason": reason, "bytes_b64": base64.b64encode(b).decode(),
                "root": root_override or sha256(b), "video": video, "segs": segs}

    def set_field(path, value):
        def m(h):
            target = h
            for key in path[:-1]:
                target = target[key]
            target[path[-1]] = value
        return m

    def thirty_three_renditions(h):
        # 32 more renditions, each with a playlist entry of its own (distinct name and sha256).
        for i in range(32):
            name = f"x{i}.m3u8"
            h["files"].append({"name": name, "role": "playlist", "sha256": f"{i + 1:064x}", "size": 100})
            h["renditions"].append(dict(h["renditions"][0], id=f"x{i}", playlist=name))

    hashlist_invalid = [
        hashlist_case("root-mismatch", "sha256(bytes) must equal the manifest root", lambda h: None,
                      root_override="00" * 32),
        hashlist_case("video-mismatch", "video must equal the manifest's namespace:video-id",
                      set_field(["video"], f"{NAMESPACE}:another-video")),
        hashlist_case("segs-mismatch", "manifest segs must equal len(files)", lambda h: None,
                      segs=len(files) + 1),
        hashlist_case("version-2", "v must be 1", set_field(["v"], 2)),
        hashlist_case("meta-rendition-id", "rendition id 'meta' is reserved (NFX-03 §4)",
                      set_field(["renditions", 0, "id"], "meta")),
        hashlist_case("bad-sha256", "sha256 is 64 lowercase hex", set_field(["files", 3, "sha256"], "abc")),
        hashlist_case("unknown-role", "role is one of the six", set_field(["files", 3, "role"], "trailer")),
        hashlist_case("rendition-playlist-missing", "rendition playlist names a playlist file",
                      set_field(["renditions", 0, "playlist"], "r1080.m3u8")),
        hashlist_case("no-files", "files is non-empty", set_field(["files"], [])),
        hashlist_case("duplicate-file-name", "file names are unique (NFX-05 §2)",
                      set_field(["files", 3, "name"], "init-720.mp4")),
        hashlist_case("duplicate-rendition-playlist", "renditions name distinct playlists (NFX-05 §2)",
                      lambda h: h["renditions"].append(dict(h["renditions"][0], id="480p", bandwidth=1_000_000))),
        hashlist_case("33-renditions", "at most 32 renditions (NFX-05 §2), otherwise valid",
                      thirty_three_renditions, segs=len(files) + 32),
        hashlist_case("playlist-listed-as-a-segment",
                      "a sha256 listed as a playlist is listed as nothing else (NFX-05 §2)",
                      lambda h: h["files"].append(dict(h["files"][1], name="again.m4s", role="segment")),
                      segs=len(files) + 1),
    ]
    path_like = r720.replace((fhash["seg-1"] + ".m4s").encode(), b"seg/0001.m4s")
    unlisted = r720.replace(fhash["seg-1"].encode(), ("ab" * 32).encode())
    init_uri = ('URI="' + fhash["init-720.mp4"] + '.mp4"').encode()
    duplicate_uri = r720.replace(init_uri, init_uri + b',URI="https://tracker.example/x.mp4"')
    assert duplicate_uri != r720
    playlist_invalid = [
        {"name": "path-like-uri", "reason": "playlist URIs are content names (NFX-05 §3)",
         "playlist": path_like.decode()},
        {"name": "unlisted-content-name", "reason": "every content name must be in files",
         "playlist": unlisted.decode()},
        {"name": "duplicate-uri-attribute",
         "reason": "every URI attribute counts; a tag with two is invalid (NFX-05 §3)",
         "playlist": duplicate_uri.decode()},
    ]
    more_invalid, playlist_valid = playlist_vectors(
        r720.decode(), master.decode(), init=fhash["init-720.mp4"] + ".mp4",
        segment=fhash["seg-1"] + ".m4s", thumb=fhash["thumb.jpg"], variant=sha256(r720) + ".m3u8")
    playlist_invalid += more_invalid

    # ---- 5b. Deletion (NFX-02 §6): kind 5, `a` tags only, the author's own addresses ----
    deleted_at = CREATED_AT + 100
    deletion = nostr_event(creator, 5, [["a", a_tag], ["k", "38504"]],
                           "withdrawn by the creator", deleted_at)
    foreign_a = f"38504:{schnorr_id_pubkey(seeder)}:{video}"
    deletion_invalid = [
        {"name": "foreign-address", "reason": "every `a` must be the deletion author's own address",
         "event": nostr_event(creator, 5, [["a", foreign_a]], "", deleted_at)},
        {"name": "one-of-two-foreign", "reason": "every `a`, not just one, must be the author's",
         "event": nostr_event(creator, 5, [["a", a_tag], ["a", foreign_a]], "", deleted_at)},
        {"name": "e-tag", "reason": "manifests are addressed; an `e` tag is not allowed",
         "event": nostr_event(creator, 5, [["a", a_tag], ["e", manifest["id"]]], "", deleted_at)},
        {"name": "no-a-tag", "reason": "at least one `a` tag is required",
         "event": nostr_event(creator, 5, [["k", "38504"]], "", deleted_at)},
        {"name": "not-a-manifest-address", "reason": "`a` must name a kind-38504 address",
         "event": nostr_event(creator, 5, [["a", f"30023:{manifest['pubkey']}:{video}"]], "", deleted_at)},
        {"name": "wrong-kind", "reason": "a deletion is kind 5",
         "event": nostr_event(creator, 1, [["a", a_tag]], "", deleted_at)},
    ]

    # ---- 6. canon (NFX-11 §9) ----
    canon_inputs = [
        ("key-order", '{"b":1,"a":2,"aa":3,"A":4,"é":5,"z":6}'),
        ("code-point-not-utf16", '{"\U0001F600":1,"｡":2}'),
        ("nested-and-whitespace", '{ "z" : [ 3 , { "y" : true , "x" : null } ] , "a" : false }'),
        ("string-escapes", '{"s":"q\\"b\\\\s/\\b\\f\\n\\r\\t\\u0001\\u001F\\u007f\\u00e9\\u2028 \U0001F600"}'),
        ("escaped-non-ascii-input", '{"s":"\\u00f1\\ud83d\\ude00"}'),
        ("integers", '{"a":0,"b":-1,"c":9007199254740991,"d":-9007199254740991}'),
        ("empty", '{"a":{},"b":[],"c":""}'),
        ("reject-duplicate-key", '{"a":1,"a":2}'),
        ("reject-fraction", '{"a":1.0}'),
        ("reject-exponent", '{"a":1e2}'),
        ("reject-negative-zero", '{"a":-0}'),
        ("reject-out-of-range", '{"a":9007199254740992}'),
        ("reject-lone-surrogate", '{"a":"\\ud800"}'),
        ("reject-nan", '{"a":NaN}'),
    ]
    canon_cases = []
    for name, text in canon_inputs:
        try:
            out = canon(canon_loads(text)).decode("utf-8")
            canon_cases.append({"name": name, "input": text, "canon": out})
        except NonCanonical:
            if not name.startswith("reject-"):
                raise
            canon_cases.append({"name": name, "input": text, "canon": None})
        else:
            if name.startswith("reject-"):
                raise SystemExit(f"vector bug: {name} was accepted")

    # ---- 7. Voucher (NFX-08 §5) ----
    voucher = {"v": 1, "type": "nfx-voucher", "network": NAMESPACE, "video": video,
               "seeder": schnorr_id_pubkey(seeder), "not_after": CREATED_AT + 30 * 86400}
    voucher_canon, voucher_digest, voucher_sig = sign_canon(creator, voucher)
    voucher_wire = json.dumps(voucher, indent=1)  # sender layout; verifiers re-canonicalize
    tampered = dict(voucher, not_after=voucher["not_after"] + 1)

    # ---- 8. Gossip envelope (NFX-06 §4) ----
    gossip_body = {"v": 1, "op": "here", "pubkey": schnorr_id_pubkey(seeder),
                   "beacon": beacon_content, "created_at": CREATED_AT}
    gossip_canon, gossip_digest, gossip_sig = sign_canon(seeder, gossip_body)
    gossip_wire = json.dumps(dict(gossip_body, sig=gossip_sig), ensure_ascii=False)

    # ---- 8a. NFX-12: the hyperdht endpoint and its bind (§2) ----
    # A peer key is a HyperDHT Noise key pair, i.e. an ed25519 key pair.
    peer_seed = hashlib.sha256(b"nfx-test-vector/hyperdht-peer").digest()
    peer_pk, peer_sk = sodium.crypto_sign_seed_keypair(peer_seed)
    other_seed = hashlib.sha256(b"nfx-test-vector/hyperdht-other").digest()
    _, other_sk = sodium.crypto_sign_seed_keypair(other_seed)
    seeder_hex = schnorr_id_pubkey(seeder)

    def bind_message(seeder_pubkey: str, ns: str) -> bytes:
        return f"nfx/hyperdht/1:{seeder_pubkey}:{ns}".encode()

    def bind_sig(sk: bytes, msg: bytes) -> str:
        return sodium.crypto_sign(msg, sk)[:64].hex()  # detached: crypto_sign is sig || msg

    bind_msg = bind_message(seeder_hex, NAMESPACE)
    bind = bind_sig(peer_sk, bind_msg)
    sodium.crypto_sign_open(bytes.fromhex(bind) + bind_msg, peer_pk)
    hyperdht_ep = {"t": "hyperdht", "peer": peer_pk.hex(), "bind": bind}
    https_ep = {"t": "https", "url": "https://seed.example/nfx"}

    def hd_beacon(endpoints, **fields):
        c = copy.deepcopy(beacon_content)
        c["endpoints"] = endpoints
        for k, v in fields.items():
            if v is None:
                c.pop(k, None)
            else:
                c[k] = v
        return nostr_event(seeder, 20464, beacon_tags, json.dumps(c, separators=(",", ":")), CREATED_AT)

    hd_valid = [
        {"name": "paid-hyperdht-and-https", "event": hd_beacon([hyperdht_ep, https_ep])},
        {"name": "free-hyperdht-only", "event": hd_beacon([hyperdht_ep], free=True, accepts_mints=None,
                                                          price_hint=0)},
    ]

    def hd_case(name, reason, **endpoint):
        ep = {k: v for k, v in dict(hyperdht_ep, **endpoint).items() if v is not None}
        return {"name": name, "reason": reason, "event": hd_beacon([ep, https_ep])}

    hd_invalid = [
        hd_case("peer-uppercase", "peer is 64 lowercase hex", peer=peer_pk.hex().upper()),
        hd_case("peer-63-hex", "peer is 64 lowercase hex", peer=peer_pk.hex()[:63]),
        hd_case("peer-missing", "a hyperdht endpoint has a peer", peer=None),
        hd_case("peer-not-a-string", "peer is 64 lowercase hex", peer=7),
        hd_case("bind-missing", "a hyperdht endpoint has a bind", bind=None),
        hd_case("bind-127-hex", "bind is 128 lowercase hex", bind=bind[:127]),
        hd_case("bind-uppercase", "bind is 128 lowercase hex", bind=bind.upper()),
        hd_case("bind-by-another-key", "bind verifies against peer",
                bind=bind_sig(other_sk, bind_msg)),
        hd_case("bind-for-another-network", "bind's namespace is the beacon's n",
                bind=bind_sig(peer_sk, bind_message(seeder_hex, "nfx:testnet:1"))),
        hd_case("bind-for-another-seeder", "bind's seeder is the beacon's pubkey: an endpoint "
                "copied from another seeder's beacon does not verify",
                bind=bind_sig(peer_sk, bind_message(schnorr_id_pubkey(creator), NAMESPACE))),
    ]

    # ---- 8b. NFX-10 §1: the stun endpoint ----
    stun_ep = {"t": "stun", "addrs": ["203.0.113.10:3478", "[2001:db8::1]:3478"]}
    stun_valid = [
        {"name": "paid-stun-and-https", "event": hd_beacon([https_ep, stun_ep])},
        {"name": "free-stun-ipv4-only", "event": hd_beacon([https_ep, {"t": "stun", "addrs": ["198.51.100.7:3478"]}],
                                                           free=True, accepts_mints=None, price_hint=0)},
        {"name": "four-addresses", "event": hd_beacon([https_ep, {"t": "stun", "addrs": [
            "203.0.113.10:3478", "198.51.100.7:19302", "[2001:db8::1]:3478", "[2001:db8:1::a]:3479"]}])},
    ]

    def stun_case(name, reason, **endpoint):
        ep = {k: v for k, v in dict(stun_ep, **endpoint).items() if v is not None}
        return {"name": name, "reason": reason, "event": hd_beacon([https_ep, ep])}

    stun_invalid = [
        stun_case("addrs-missing", "a stun endpoint has addrs", addrs=None),
        stun_case("addrs-not-an-array", "addrs is an array", addrs="203.0.113.10:3478"),
        stun_case("addrs-empty", "1 to 4 addresses", addrs=[]),
        stun_case("five-addresses", "1 to 4 addresses", addrs=[
            "203.0.113.10:3478", "203.0.113.11:3478", "203.0.113.12:3478", "203.0.113.13:3478", "203.0.113.14:3478"]),
        stun_case("repeated-address", "distinct addresses", addrs=["203.0.113.10:3478", "203.0.113.10:3478"]),
        stun_case("not-a-string", "addresses are strings", addrs=[3478]),
        stun_case("no-port", "ip:port", addrs=["203.0.113.10"]),
        stun_case("port-zero", "the port is not 0", addrs=["203.0.113.10:0"]),
        stun_case("port-leading-zero", "canonical text form", addrs=["203.0.113.10:03478"]),
        stun_case("ipv4-leading-zero", "canonical text form", addrs=["203.0.113.010:3478"]),
        stun_case("hostname", "an IP address, not a name", addrs=["stun.example:3478"]),
        stun_case("url", "an address, not a stun: URL", addrs=["stun:203.0.113.10:3478"]),
        stun_case("ipv6-unbracketed", "IPv6 in brackets", addrs=["2001:db8::1:3478"]),
        stun_case("ipv6-uppercase", "RFC 5952: lowercase", addrs=["[2001:DB8::1]:3478"]),
        stun_case("ipv6-not-compressed", "RFC 5952: longest zero run compressed", addrs=["[2001:db8:0::1]:3478"]),
        stun_case("ipv6-zone", "no zone", addrs=["[fe80::1%2]:3478"]),
        stun_case("ipv4-mapped", "IPv4 is never written inside IPv6", addrs=["[::ffff:203.0.113.10]:3478"]),
        stun_case("ipv4-compatible", "IPv4 is never written inside IPv6 (deprecated ::a.b.c.d)",
                  addrs=["[::203.0.113.10]:3478"]),
    ]

    # How many renditions' iroh tickets fit in a gossip envelope beside a hyperdht endpoint
    # (NFX-06 §4: 4 KiB on the wire; nutflixd sends nothing above 4096 - 64). Every rendition's
    # ticket has the 720p ticket's length, which is what a ticket for the same endpoint has.
    rendition_ids = ["2160p", "1440p", "1080p", "720p", "540p", "480p", "360p", "240p", "144p",
                     "audio-hi", "audio-lo", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9"]

    def envelope_bytes(n: int, with_hyperdht: bool) -> int:
        c = copy.deepcopy(beacon_content)
        iroh_ep = copy.deepcopy(c["endpoints"][0])
        iroh_ep["tickets"] = {rid: tickets["720p"]["string"] for rid in rendition_ids[:n]}
        iroh_ep["tickets"]["meta"] = tickets["meta"]["string"]
        c["endpoints"] = [iroh_ep] + ([hyperdht_ep] if with_hyperdht else [])
        body = {"v": 1, "op": "here", "pubkey": seeder_hex, "beacon": c, "created_at": CREATED_AT}
        _, _, sig = sign_canon(seeder, body)
        return len(canon(dict(body, sig=sig)))

    def renditions_that_fit(limit: int, with_hyperdht: bool) -> int:
        n = 0
        while n < len(rendition_ids) and envelope_bytes(n + 1, with_hyperdht) <= limit:
            n += 1
        if n == len(rendition_ids):
            raise SystemExit("vector bug: extend rendition_ids")
        return n

    gossip_budget = {
        "layout": "compact (canon) envelope: an iroh endpoint with one ticket per rendition plus "
                  "'meta', and optionally the hyperdht endpoint above",
        "hyperdht_endpoint_bytes": len(canon(hyperdht_ep)) + 1,
        "limits": {
            str(limit): {"without_hyperdht": renditions_that_fit(limit, False),
                         "with_hyperdht": renditions_that_fit(limit, True)}
            for limit in (4096, 4096 - 64)
        },
    }

    # ---- 8c. NFX-03 §4: the renditions an https endpoint's origin serves ----
    # Optional; absent means every rendition. A seeder that holds only some renditions names
    # them, as its iroh tickets and its webrtc endpoint do.
    iroh_ep = beacon_content["endpoints"][0]
    webrtc_ep = beacon_content["endpoints"][2]
    held_valid = [
        {"name": "https-names-one-rendition",
         "event": hd_beacon([dict(https_ep, renditions=["720p"])])},
        {"name": "iroh-https-and-webrtc-name-the-same-rendition",
         "event": hd_beacon([iroh_ep, dict(https_ep, renditions=["720p"]), webrtc_ep])},
        {"name": "https-names-two-of-several", "event": hd_beacon(
            [dict(https_ep, renditions=["1080p", "360p"])], chunks=5, free=True,
            accepts_mints=None, price_hint=0)},
        {"name": "https-without-renditions-serves-every-rendition", "event": hd_beacon([https_ep])},
    ]

    def held_case(name, reason, renditions):
        return {"name": name, "reason": reason,
                "event": hd_beacon([iroh_ep, dict(https_ep, renditions=renditions)])}

    held_invalid = [
        held_case("renditions-empty", "present, it names 1 or more renditions", []),
        held_case("renditions-not-an-array", "an array of rendition ids", "720p"),
        held_case("renditions-null", "an array of rendition ids", None),
        held_case("renditions-meta", "`meta` is reserved (NFX-03 §4)", ["meta"]),
        held_case("renditions-empty-id", "rendition ids are non-empty", [""]),
        held_case("renditions-repeated", "distinct ids", ["720p", "720p"]),
        held_case("renditions-not-a-string", "rendition ids are strings", [720]),
    ]

    # ---- 8d. NFX-12 §2: the renditions a hyperdht endpoint serves ----
    # The https rule of 8c on the hyperdht endpoint: optional, absent means every rendition. A
    # seeder of some renditions, such as a viewer keeping what it watched (NFX-18), names them.
    # Appended to beacon-hyperdht.json's lists, after the cases already there.
    hd_valid += [
        {"name": "hyperdht-names-one-rendition", "event": hd_beacon(
            [dict(hyperdht_ep, renditions=["720p"])], chunks=5, free=True,
            accepts_mints=None, price_hint=0)},
        {"name": "iroh-hyperdht-and-webrtc-name-the-same-rendition", "event": hd_beacon(
            [iroh_ep, dict(hyperdht_ep, renditions=["720p"]), webrtc_ep], chunks=5, free=True,
            accepts_mints=None, price_hint=0)},
    ]

    def hd_held_case(name, reason, renditions):
        return {"name": name, "reason": reason,
                "event": hd_beacon([dict(hyperdht_ep, renditions=renditions), https_ep])}

    hd_invalid += [
        hd_held_case("renditions-empty", "present, it names 1 or more renditions", []),
        hd_held_case("renditions-not-an-array", "an array of rendition ids", "720p"),
        hd_held_case("renditions-null", "an array of rendition ids", None),
        hd_held_case("renditions-meta", "`meta` is reserved (NFX-03 §4)", ["meta"]),
        hd_held_case("renditions-empty-id", "rendition ids are non-empty", [""]),
        hd_held_case("renditions-repeated", "distinct ids", ["720p", "720p"]),
        hd_held_case("renditions-not-a-string", "rendition ids are strings", [720]),
    ]

    # ---- 8a (cont.). NFX-12 nfx/files/1 and pay/1 over Protomux (§§4-5) ----
    def u32(n: int) -> bytes:
        return n.to_bytes(4, "little")

    init_name = "init-720.mp4"
    init_bytes = fabricated[init_name]
    init_sha = sha256(init_bytes)
    assert any(f["sha256"] == init_sha and f["size"] == len(init_bytes) for f in hashlist["files"])
    req = 7
    frame = 512  # a vector-sized frame; the limit is 65,536 bytes of payload
    transfer = [{"index": 0, "name": "get", "hex": (u32(req) + bytes.fromhex(init_sha)).hex()}]
    for at in range(0, len(init_bytes), frame):
        transfer.append({"index": 1, "name": "data", "hex": (u32(req) + init_bytes[at:at + frame]).hex()})
    transfer.append({"index": 2, "name": "end", "hex": u32(req).hex()})
    hello = json.dumps({"t": "hello", "video": video, "session": "0123456789abcdef" * 2},
                       separators=(",", ":")).encode()
    files1 = {
        "description": "NFX-12 §4 nfx/files/1 and §5 nfx/pay/1 on Protomux. Each message is its "
                       "raw bytes under the pinned type index; u32 = 4-byte little endian. "
                       "'transfer' fetches the hash-list vector's init file: the payloads of its "
                       "'data' frames, in order, are the file, whose sha256 is the get's sha and "
                       "whose length is its files[].size. Every 'invalid' message MUST make the "
                       "receiver close the channel; it is on nfx/files/1 unless its 'protocol' "
                       "is 'pay', and one given by 'length' has that many bytes.",
        "video": video,
        "protocols": {"files": "nfx/files/1", "pay": "nfx/pay/1"},
        "channel_id_hex": video.encode().hex(),
        "types": {"files": ["get", "data", "end", "missing"], "pay": ["msg"]},
        "transfer": {"file": init_name, "sha256": init_sha, "size": len(init_bytes), "messages": transfer},
        "free_mode_missing": {"index": 3, "name": "missing", "hex": u32(req).hex()},
        "pay": {"index": 0, "name": "msg", "hex": hello.hex()},
        "max_pay_message_bytes": 32767,
        "max_data_payload_bytes": 65536,
        "invalid": [
            {"name": "get-35-bytes", "index": 0, "hex": (u32(req) + bytes.fromhex(init_sha)[:31]).hex()},
            {"name": "get-37-bytes", "index": 0, "hex": (u32(req) + bytes.fromhex(init_sha) + b"\0").hex()},
            {"name": "data-empty-payload", "index": 1, "hex": u32(req).hex()},
            {"name": "data-payload-over-64-kib", "index": 1, "length": 4 + 65537},
            {"name": "end-3-bytes", "index": 2, "hex": u32(req).hex()[:6]},
            {"name": "end-5-bytes", "index": 2, "hex": (u32(req) + b"\0").hex()},
            {"name": "missing-5-bytes", "index": 3, "hex": (u32(req) + b"\0").hex()},
            {"name": "unknown-files-index", "index": 4, "hex": u32(req).hex()},
            {"name": "pay-with-newline", "index": 0, "protocol": "pay", "hex": (hello + b"\n").hex()},
            {"name": "pay-over-32767-bytes", "index": 0, "protocol": "pay", "length": 32768},
        ],
    }

    # ---- 8b. Licensed-mode encryption (NFX-08 §2), generated by libsodium ----
    video_key = hashlib.sha256(b"nfx-test-vector/video-key").digest()
    enc_name = "init-720.mp4"
    enc_nonce = hashlib.sha256(f"nfx-test-vector/nonce/{enc_name}".encode()).digest()[:24]
    enc_aad = f"{video}/{enc_name}".encode()
    enc_plain = fabricated["init-720.mp4"]
    enc_ct = sodium.crypto_aead_xchacha20poly1305_ietf_encrypt(enc_plain, enc_aad, enc_nonce, video_key)
    enc_stored = enc_nonce + enc_ct
    wrong_aad = f"{video}/seg0.m4s"
    try:
        sodium.crypto_aead_xchacha20poly1305_ietf_decrypt(enc_ct, wrong_aad.encode(), enc_nonce, video_key)
        raise SystemExit("vector bug: wrong aad decrypted")
    except nacl.exceptions.CryptoError:
        pass

    # ---- 9. Derived identifiers (NFX-01 §2, NFX-06 §4, NFX-10 §2, NFX-12 §3) ----
    def web_swarm(ns, vid, rendition):
        swarm_id = f"nfx/1/web/{ns}:{vid}/{rendition}"
        # NFX-10 §2: p2p-media-loader v4 computeInfoHash = base64(sha1(id)[0..15]).
        infohash = base64.b64encode(hashlib.sha1(swarm_id.encode()).digest()[:15]).decode()
        return {"rendition": rendition, "stream_swarm_id": swarm_id, "tracker_infohash": infohash}

    def derived_for(ns, vid):
        return {
            "namespace": ns, "video_id": vid, "d": f"{ns}:{vid}",
            "swarm_topic": sha256(f"nfx/1/swarm/{ns}/{vid}".encode()),
            "web_swarms": [web_swarm(ns, vid, r) for r in ("1080p", "720p", "360p")],
            "hyper_topic": sha256(f"nfx/1/hyper/{ns}/{vid}".encode()),
        }

    derived = {
        "description": "Derived identifiers and namespace/video-id grammar cases.",
        "videos": [derived_for(NAMESPACE, VIDEO_ID), derived_for("nfx:testnet:1", VIDEO_ID),
                   derived_for("nfx:acme-cdn:7", "a1b2c3d")],
        "a_tag": {"creator": manifest["pubkey"], "d": video, "a": a_tag},
        "namespaces_valid": ["nfx:mainnet:1", "nfx:testnet:1", "nfx:regtest:1", "nfx:mainnet:0",
                             "nfx:mainnet:12", "nfx:acme-cdn:1", "nfx:ab:7", "nfx:" + "a" * 32 + ":1"],
        "namespaces_invalid": ["nutflix:mainnet:1", "NFX:mainnet:1", "nfx:Mainnet:1", "nfx:mainnet:01",
                               "nfx:mainnet:-1", "nfx:mainnet", "nfx::1", "nfx:a:1",
                               "nfx:" + "a" * 33 + ":1", "nfx:mainnet:1 ", "nfx:acme_cdn:1", "",
                               "nfx:mainnet:1:salt-flats-dusk"],
        "video_ids_valid": ["salt-flats-dusk", "abcdefg", "0123456", "a" * 63, "a-------"],
        "video_ids_invalid": ["abcdef", "-abcdefg", "a" * 64, "Salt-flats", "salt_flats", "salt flats", ""],
    }

    outputs = {
        "hashlist.json": {
            "description": "NFX-05 hash list for the 2026-09 test vector video. "
                           "Its exact byte content hashed with sha256 gives the manifest root.",
            "video": video,
            "rendered_bytes_sha256": root,
            "note": "Vectors for fabricated bytes: 'fabricated' maps name -> base64 content. "
                    "'valid_playlists' are more playlists a check against this hash list MUST "
                    "accept (§3.1); they are not files of it.",
            "hashlist": hashlist,
            "fabricated": {k: base64.b64encode(v).decode() for k, v in fabricated.items()},
            "playlists": {"master.m3u8": master.decode(), "r720.m3u8": r720.decode()},
            "valid_playlists": playlist_valid,
        },
        "hashlist-invalid.json": {
            "description": "NFX-05 hash lists and playlists every implementation MUST reject. "
                           "Each hash-list case gives the exact bytes (base64) and the manifest "
                           "context it is checked against (root, video, segs). Playlist cases are "
                           "checked against the valid hash list in hashlist.json. A 'files' case "
                           "is a file whose hash is right and whose listed role is not (§4).",
            "hashlists": hashlist_invalid,
            "playlists": playlist_invalid,
            "files": hidden_playlist_vectors(r720.decode()),
        },
        "manifest.json": {
            "description": "NFX-02 manifest (kind 38504), licensed mode. "
                           "Deterministic signature: aux_rand = 32 zero bytes.",
            "secret_keys_DO_NOT_USE": secrets,
            "event": manifest,
        },
        "manifest-open.json": {
            "description": "NFX-02 manifest, open mode: the §6 delisting update of the licensed "
                           "vector (same d, newer created_at, licensed-only tags removed). Carries "
                           "one unknown tag, which readers MUST ignore. MUST parse.",
            "secret_keys_DO_NOT_USE": {"creator": secrets["creator"]},
            "event": manifest_open,
        },
        "manifest-invalid.json": {
            "description": "Correctly signed kind-38504 events (except where the case says "
                           "otherwise) that every L1 reader MUST reject (NFX-02 §4). 'reason' "
                           "is informative, not a required error code.",
            "secret_keys_DO_NOT_USE": {"creator": secrets["creator"]},
            "cases": invalid,
        },
        "beacon.json": {
            "description": "NFX-03 beacon (kind 20464, TTL 120) with one endpoint of every "
                           "registered type (NFX-11 §3). The iroh tickets are real (see "
                           "tickets.json).",
            "secret_keys_DO_NOT_USE": {"seeder": secrets["seeder"]},
            "now": now,
            "event": beacon,
        },
        "beacon-invalid.json": {
            "description": "Correctly signed kind-20464 events that MUST be rejected, checked "
                           "at 'now'. 'unknown_endpoint_only' MUST parse (unknown endpoint "
                           "types are skipped, NFX-03 §4) but leaves no usable endpoint.",
            "secret_keys_DO_NOT_USE": {"seeder": secrets["seeder"]},
            "now": now,
            "cases": beacon_invalid,
            "unknown_endpoint_only": beacon_unknown_only,
        },
        "beacon-renditions.json": {
            "description": "NFX-03 §4 https endpoints that name the renditions their origin "
                           "serves, in correctly signed kind-20464 beacons, checked at 'now'. "
                           "'renditions' is optional and absent means every rendition; present, "
                           "it is a non-empty array of distinct rendition ids, none of them "
                           "'meta'. A reader that implements the field MUST accept 'valid' and "
                           "MUST reject every 'invalid' beacon whole; a reader that does not "
                           "ignores the field (NFX-01 §4) and accepts them all, reading each "
                           "origin as serving every rendition.",
            "secret_keys_DO_NOT_USE": {"seeder": secrets["seeder"]},
            "now": now,
            "valid": held_valid,
            "invalid": held_invalid,
        },
        "beacon-hyperdht.json": {
            "description": "NFX-12 §2 hyperdht endpoints in correctly signed kind-20464 beacons, "
                           "checked at 'now'. 'bind' = Ed25519(peer key, utf8(\"nfx/hyperdht/1:\" "
                           "+ seeder + \":\" + namespace)), RFC 8032. A reader implementing NFX-12 "
                           "MUST accept 'valid' and MUST reject every 'invalid' beacon whole; a "
                           "reader that does not implement it skips the endpoint and accepts them "
                           "all (NFX-03 §4). The optional 'renditions' follows the https "
                           "endpoint's rule (NFX-03 §4): absent means every rendition; present, "
                           "a non-empty array of distinct rendition ids, none of them 'meta'. "
                           "'gossip_budget' counts the renditions whose tickets "
                           "fit in one NFX-06 §4 envelope with and without the endpoint.",
            "secret_keys_DO_NOT_USE": {"seeder": secrets["seeder"], "hyperdht_peer": peer_seed.hex(),
                                       "hyperdht_other": other_seed.hex()},
            "now": now,
            "bind": {"seeder": seeder_hex, "namespace": NAMESPACE, "peer": peer_pk.hex(),
                     "message_utf8": bind_msg.decode(), "sig": bind},
            "valid": hd_valid,
            "invalid": hd_invalid,
            "gossip_budget": gossip_budget,
        },
        "beacon-stun.json": {
            "description": "NFX-10 §1 stun endpoints in correctly signed kind-20464 beacons, checked at "
                           "'now'. Each address is ip:port in canonical text form (an IPv4 address, or "
                           "a bracketed RFC 5952 IPv6 address with no zone, never IPv4 written inside "
                           "IPv6), with a port that is not 0; 1 to 4 distinct addresses. A reader that "
                           "implements the endpoint MUST accept 'valid' and MUST reject every 'invalid' "
                           "beacon whole; a reader that does not skips the endpoint and accepts them all "
                           "(NFX-03 §4). Whether an address is global unicast is a page's choice when it "
                           "uses one (NFX-10 §1), not a parsing rule.",
            "secret_keys_DO_NOT_USE": {"seeder": secrets["seeder"]},
            "now": now,
            "valid": stun_valid,
            "invalid": stun_invalid,
        },
        **meshsig_vectors(keypair, schnorr_id_pubkey, nostr_event),
        **stunad_vectors(keypair, nostr_event),
        **lookup_vectors(keypair, schnorr_id_pubkey, nostr_event, secrets, a_tag, beacon_content),
        **filechan_vectors(keypair, schnorr_id_pubkey, nostr_event, namespace=NAMESPACE, a_tag=a_tag,
                           root=root, hashlist_bytes=hashlist_bytes, fabricated=fabricated,
                           files=files, beacon_content=beacon_content),
        "files1.json": files1,
        "canon.json": {
            "description": "NFX-11 §9 canonical JSON. 'input' is received JSON text; 'canon' "
                           "is the exact canonical text, or null when the input is "
                           "non-canonicalizable and MUST be rejected.",
            "cases": canon_cases,
        },
        "voucher.json": {
            "description": "NFX-08 §5 free-seeder voucher for the manifest vector's "
                           "free_seeder. sig = BIP-340(creator, sha256(canon(voucher))), "
                           "aux_rand = 32 zero bytes. 'wire' is a sender layout; verifiers "
                           "MUST re-canonicalize. 'tampered' MUST fail against the same sig. "
                           "A mint accepts it only from a request NIP-98-signed by 'seeder' "
                           "(NFX-08 §5).",
            "secret_keys_DO_NOT_USE": {"creator": secrets["creator"]},
            "creator_pubkey": manifest["pubkey"],
            "manifest_a": a_tag,
            "voucher": voucher,
            "wire": voucher_wire,
            "canon": voucher_canon.decode("utf-8"),
            "digest": voucher_digest.hex(),
            "sig": voucher_sig,
            "tampered": tampered,
        },
        "gossip.json": {
            "description": "NFX-06 §4 gossip envelope ('here') signed by the seeder over "
                           "sha256(canon(body)), body = message without sig. 'wire' is a "
                           "sender layout; verifiers MUST re-canonicalize.",
            "secret_keys_DO_NOT_USE": {"seeder": secrets["seeder"]},
            "topic": sha256(f"nfx/1/swarm/{NAMESPACE}/{VIDEO_ID}".encode()),
            "wire": gossip_wire,
            "canon": gossip_canon.decode("utf-8"),
            "digest": gossip_digest.hex(),
            "sig": gossip_sig,
        },
        "deletion.json": {
            "description": "NFX-02 §6 deletion of the manifest vector's address by its creator "
                           "(kind 5, `a` tags only, created after the manifest). Readers treat "
                           "that manifest as deleted; 'cases' MUST all be rejected as NFX "
                           "deletions.",
            "secret_keys_DO_NOT_USE": {"creator": secrets["creator"]},
            "manifest_a": a_tag,
            "event": deletion,
            "cases": deletion_invalid,
        },
        "tickets.json": {
            "description": "NFX-06 §2 iroh collections and tickets for the hash-list vector. "
                           "Each collection's members are hashed with BLAKE3; 'hash_seq' is "
                           "their concatenation and 'blake3' its BLAKE3, the collection's "
                           "address. 'meta' = hash list, then every playlist, thumb and "
                           "subtitle in files order; '720p' = init, then segments in playlist "
                           "order. A ticket is an iroh-blobs 0.103 BlobTicket: 'bytes' per the "
                           "layout in NFX-06 §2, 'string' = \"blob\" + lowercase unpadded "
                           "RFC 4648 base32 of them. The endpoint id is the ed25519 public key "
                           "of the 'iroh_node' seed and equals the beacon endpoint's 'node'.",
            "secret_keys_DO_NOT_USE": {"iroh_node": iroh_seed.hex()},
            "endpoint": {"endpoint_id": iroh_pk.hex(), "relay_url": relay_url, "direct_addresses": direct},
            "collections": collections,
            "tickets": tickets,
        },
        "derived.json": derived,
        "pay1.json": pay1_vectors(),
        **ratings_vectors(keypair, schnorr_id_pubkey, nostr_event),
        "licensed.json": {
            "description": "NFX-08 §2 licensed-mode encryption of one file: stored = nonce || "
                           "XChaCha20-Poly1305-Encrypt(K, nonce, plaintext, aad) (IETF construction, "
                           "ciphertext || 16-byte tag), aad = utf8(video + '/' + name). Generated with "
                           "libsodium. Decrypting with 'wrong_aad' MUST fail. Standalone: the manifest "
                           "vector's hash list is not re-encrypted.",
            "secret_keys_DO_NOT_USE": {"video_key": video_key.hex()},
            "video": video,
            "name": enc_name,
            "aad": enc_aad.decode(),
            "nonce": enc_nonce.hex(),
            "plaintext_b64": base64.b64encode(enc_plain).decode(),
            "stored_b64": base64.b64encode(enc_stored).decode(),
            "stored_sha256": sha256(enc_stored),
            "wrong_aad": wrong_aad,
        },
    }

    rc = 0
    for fname, payload in outputs.items():
        text = json.dumps(payload, indent=2, ensure_ascii=False) + "\n"
        path = HERE / fname
        if args.verify:
            try:
                current = path.read_text()
            except FileNotFoundError:
                print(f"MISSING {fname}")
                rc = 1
                continue
            if current == text:
                print(f"OK      {fname}")
            else:
                print(f"DIFFERS {fname}")
                rc = 1
        else:
            path.write_text(text)
            print(f"wrote   {fname}")
    return rc


if __name__ == "__main__":
    sys.exit(main())

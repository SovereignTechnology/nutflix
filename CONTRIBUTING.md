# Contributing to NFX

Thanks for taking an interest. NFX is a Nostr-identified, peer-seeded video network. This
repository holds the specification (`spec/`), the Rust reference implementation
(`crates/`) and a browser test player (`web/player/`). Start with the
[README](README.md) and [`spec/README.md`](spec/README.md);
[`docs/nfx/status.md`](docs/nfx/status.md) records what is built and what comes next.

## Ground rules

- By contributing you agree your work is licensed under **AGPL-3.0-or-later**, the same
  licence as the project, except for specification text in `spec/`, which is CC0
  (`spec/README.md`). There is no CLA and copyright stays with you.
- Be civil. See [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- Never commit secrets: API tokens, private keys, `.env` files, credentials of any kind.
  `.gitignore` blocks the common cases, but it is not a safety net you should rely on.

## Where changes go

New work goes in `spec/`, `crates/`, `web/` and `docs/nfx/`, plus decision records in
`docs/decisions/` and the root documents.

## Workflow

1. Open an issue first for anything non-trivial, so design discussion happens before the
   code exists.
2. Spec first. A wire change is an edit to the document in `spec/` plus a regenerated
   test vector, and only then code (see below).
3. Branch off `main` and keep commits focused so the history stays readable.
4. Run `crates/ci/check.sh` before you push (see below).
5. Open a pull request against `main`. Explain *why*, not just *what*; the diff already
   shows what changed.
6. CI must pass. Review must approve. Then it merges. `ci.yml` is two jobs: the lock job
   and the check job, which runs `crates/ci/check.sh`. A pull request also runs
   `depth.yml` (line coverage against `crates/coverage-floor.txt`, and `cargo check` on
   the next rustc), `zizmor.yml` (the workflow lint) and, when it touches `web/player/`,
   `nfx-nat-browsers.yml`. You can run `check.sh` yourself before you push: it runs
   `crates/ci/check-locked.sh`'s checks too, though the verdict on the money code is the
   lock job's.

The money code is locked: a change under `crates/nfx-pay`, `crates/nfx-pay-wire` or any
other path that `crates/ci/check-locked.sh` lists fails CI until it has been reviewed
and re-pinned. See [`docs/nfx/m2-plan.md`](docs/nfx/m2-plan.md) before you touch it.

## Spec first

- `spec/test-vectors/generate.py` is the source of truth for the test vectors. After a
  spec change, regenerate them and check the result is byte-exact:

  ```sh
  python3 spec/test-vectors/generate.py            # regenerate
  python3 spec/test-vectors/generate.py --verify   # byte-exact re-check
  ```

- The JSON schemas in `spec/schemas/` must keep agreeing with the vectors
  (`python3 spec/schemas/check.py`).
- No document is frozen before nfx 0.10.0 (since 2026-11-27; NFX-01 to NFX-06 were, from
  M0 and M1). Until then a spec change is an edit in place with a line in the document's
  changelog. Once a document is frozen it changes only by a `specver` bump (NFX-01 §4). Typos and clarifications that change no behaviour may be fixed in place,
  with a line in the document's changelog; the status model is in
  [`spec/README.md`](spec/README.md). Documents marked Draft may change in place.

## Checks

Run everything `ci.yml`'s check job runs with one command:

```sh
PYTHON=path/to/venv/bin/python crates/ci/check.sh
```

The check job runs this same script. In order, it:

1. runs the locked-paths check first, before any unpinned code runs;
2. recomputes the spec test vectors and compares them with the files on disk;
3. checks the JSON schemas against the vectors;
4. checks that the cached crate sources match `Cargo.lock`, then runs
   `cargo fetch --locked`;
5. runs `cargo fmt --check`, `cargo clippy` with warnings denied, and `cargo test`;
6. packages a real clip with ffmpeg, only if `ffmpeg` is on `PATH`
   (`NFX_FFMPEG` and `NFX_FFPROBE` point at other binaries);
7. runs `cargo deny check`;
8. runs the `nfx-proto`, `nfx-pay-wire` and `nfx-wasm` tests for `wasm32` under Node
   (`NFX_SKIP_WASM=1` skips this step);
9. runs the locked-paths check once more, then builds and tests the money crates alone
   and checks that they were built only from their pinned files and dependencies.

It needs:

- a Python 3 virtual environment with `coincurve`, `PyNaCl`, `blake3` and `jsonschema`,
  passed as `PYTHON`;
- a Rust toolchain at least as new as `rust-version` in `crates/Cargo.toml`, with
  `clippy`, `rustfmt` and the `wasm32-unknown-unknown` target;
- `cargo-deny` for the `cargo deny check` step, which always runs;
- `wasm-pack` and Node (use the version pinned in `.github/workflows/ci.yml`) for the
  `wasm32` step, unless you skip it with `NFX_SKIP_WASM=1`.

The versions CI uses are pinned in `.github/workflows/ci.yml`. A clean test build is
heavy; CI sets `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_PROFILE_TEST_DEBUG=0` and
`CARGO_INCREMENTAL=0` to keep it light (and `CARGO_BUILD_JOBS=2` for the lock's own
builds), and you can do the same.

## Code rules

- **No hand-written crypto.** Use libraries (RustCrypto, iroh, nostr-sdk, libsodium);
  never implement hashing, signatures, key derivation or encryption yourself. One
  exception is recorded where it lives: `crates/nfx-proto/src/nip44.rs` writes HMAC-SHA256
  and HKDF out over RustCrypto's `sha2` (the `hmac` crate would change the money crates'
  pinned dependency closure), checked against RFC 4231, RFC 5869 and the NIP-44 vectors.
- **`nfx-proto` is pure:** no I/O, no clock (callers pass `now`) and no RNG, so the same
  code builds and verifies natively and under `wasm32`.
- The workspace forbids `unsafe` code (`unsafe_code = "forbid"`).

## Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/):

```text
<type>(<optional scope>): <short imperative summary>

<optional body explaining motivation and context>
```

Types used in this repository: `feat`, `fix`, `docs`, `spec` (changes under `spec/`),
`spike` (spike code and results), `test`, `refactor`, `build`, `ci`, `chore`, `deps`,
`release` and `merge` (merge commits). The scope is a crate or area, for example
`nutflixd`, `nfx-proto`, `crates` or `web`, and may be omitted. Much of the history, and
most of it since 2026-11-19, names the crate or area in place of a type (`nfx-pay: …`,
`relay: …`, `stun: …`, `player: …`); either form is fine. A real subject from the
history: `spec: freeze NFX-02..06 at M1 (2026-09-24)`.

Subject line: imperative mood, no trailing full stop, ideally under 72 characters.

Do **not** add `Co-Authored-By` trailers or tool-attribution lines.

## Architectural decisions

Anything that constrains the project long-term — language, framework, datastore,
protocol — gets a short record in `docs/decisions/NNNN-title.md` covering the context,
the decision and the consequences. Future contributors need to know why, not just what.

## Reporting a security issue

Do not open a public issue for a vulnerability. Email <git@sovit.xyz> with details and
reproduction steps, and allow reasonable time for a fix before disclosing. See
[SECURITY.md](SECURITY.md).

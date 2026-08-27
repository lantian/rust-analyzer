# cide fork guide (read this first on the `cide` branch)

Everything below the `---` divider is **upstream rust-analyzer's own CLAUDE.md**, kept
verbatim; when an upstream merge conflicts in this file, keep this section on top and take
their side of the divider. This section is the fork's merge-survival guide.

This is **cide's fork of rust-analyzer** (branch `cide`, cut from the upstream release tag
the branch point names — currently `2026-08-24` / `5c156cdfb`). It adds a **disk-backed
index** so the server does not hold everything in memory: the salsa database persists to a
snapshot, the heavy queries carry LRU caps, and evicted memos reload from a disk tier
instead of recomputing. cide bundles the release build as the `cide-rust-analyzer` sidecar;
the decision record is cide's `docs/adr/0011`, and the honest status (measurements, cuts,
open items) is cide's `README.md` milestone M25.

**This repo cannot build without its sibling `../salsa`** — cide's salsa fork, wired through
`[patch.crates-io]`. The manifest's `../salsa` resolves relative to *this* checkout, so the
two must stay siblings of each other wherever the pair lives. Read `../salsa/CLAUDE.md`
before touching the persistence machinery; several invariants live on that side.

## Merging upstream

The standing policy (ADR 0011): rebase or merge onto upstream **release tags**, deliberately,
not continuously. Upstream wins on everything *except* the inventory below — the cide surface
is ~69 files, +2600 lines against the base tag, and most of it is serde plumbing that merges
cleanly. What needs care is the invariants section: those break **without compile errors**.

After any merge: cide's `packaging/rust-analyzer.lock` must move to the new rev in the same
review, and `CFG_RELEASE` stamps the version — the build stamp gates snapshot validity, so a
rebase invalidates every user's snapshot exactly once, which is correct and needs no action.

### The cide surface, by area

- **`crates/rust-analyzer/src/cide_persist.rs`** — entirely ours, no upstream counterpart;
  merges never conflict here. The disk index lifecycle: snapshot save/restore, validity
  (FORMAT_VERSION + build stamp + workspace key), the VFS pre-seed, the redb memo store
  (`RedbMemoStore`) with its expiry/compaction sweep, `install_memo_store`'s epoch guard.
- **`rust-toolchain.toml`** — entirely ours; upstream ships none. It pins the compiler this
  fork is built with, because `[workspace.package] rust-version` states 1.95 and the code
  does not honour it (upstream's token-tree storage rewrite uses `std::assert_matches` and
  `hint::cold_path`). Without this file a build takes rustup's default, which is a different
  compiler on cide's release runners than on any developer machine — the failure is
  CI-only, arrives 36 crates at a time, and looks nothing like a missing file. An upstream
  merge will not conflict with it and a fresh clone of upstream will not have it: check it is
  still here after any rebase, and raise the channel rather than deleting it when upstream
  needs something newer.
- **`Cargo.toml`** — the `[patch.crates-io]` salsa line, salsa's `persistence` feature,
  `serde` features on text-size/smallvec/thin-vec/either/bitflags/semver, `redb` and
  `rmp-serde` workspace deps. A merge dropping any of these fails loudly at build; the trap
  is upstream **bumping its salsa version** — see invariant 6.
- **`crates/base-db`** — `persist.rs` codecs, `persist` attributes on all seven inputs,
  `Files::repopulate_after_restore`, `rebuild_crates_map_after_restore`, `SourceRoot` manual
  serde, `impl_intern_key!` carrying `persist`.
- **`crates/ide-db/src/lib.rs`** — `serialize_to_vec` / `from_persisted`: the snapshot codec
  (named MessagePack via rmp-serde — must agree with the store codec in `../salsa`; they are
  the two halves of FORMAT_VERSION 3), eager view registration
  (`zalsa_register_downcaster`), and the post-restore repairs (`Files`, crates map,
  `ProcMacros::reset_after_restore`).
- **`crates/rust-analyzer/src/config.rs`** — the out-of-band reads of cide's
  `initializationOptions`: `cide.diskIndex.dir` and `cide.diskIndex.lru.*` via
  `get_field_json`'s underscore→pointer mapping.
- **`crates/rust-analyzer/src/global_state.rs`** — `DiskIndex::start` in `GlobalState::new`
  and the LRU-cap application right after it (the one point all construction paths cross).
- **`crates/rust-analyzer/src/main_loop.rs`** — the restore window in `handle_vfs_msg`, the
  deletion reconciliation at `Progress::End`, the shutdown save, and the idle save **before**
  the GC block (invariant 4 — the ordering a merge-conflict resolution is most likely to
  silently undo).
- **`crates/rust-analyzer/src/cli/analysis_stats.rs` + `cli/flags.rs`** — the `--persist`
  roundtrip harness: save → load into a pristine DB → oracle compare → warm walk, plus the
  memo-store install and its gets/hits report. This is the measurement instrument; keep it
  working before trusting any number.
- **`crates/{vfs,span,intern,tt,mbe,cfg,edition,paths,hir-expand,hir-def}`** — serde
  derives and hand-written codecs so item trees, the macro world, and def maps round-trip.
  The hand-written ones exist for reasons a derive cannot carry: `Name` serializes as a bare
  string (map-key rule), struct-keyed maps go through `map_as_pairs`, bitflags through
  explicit bits codecs, `ExpandError`'s Arc manually. The four heavy queries
  (`file_item_tree_query`, `block_item_tree_query`, `crate_local_def_map`, `block_def_map`)
  carry `persist, lru = N` — if upstream renames or re-signatures one, the attribute must
  follow it.
- **`crates/hir-ty`** — `lru` caps ONLY (infer 2048, MIR 512/512/256, layouts 1024) and a
  doc block on `HirDatabase` explaining why **nothing in hir-ty persists**: `InferenceResult`
  holds `rustc_type_ir` arena-interned types with no serde surface. Do not "fix" this during
  a merge; it is a recorded wall, not an omission.

### Invariants a merge can break silently

1. **The transitive persist closure.** A persisted query's *value* must not contain an id of
   a non-persisted ingredient — the failure is a save-time panic, sometimes only on a large
   workspace. Upstream adding a field to a persisted value type is the trigger. The
   roundtrip harness on a real corpus is the only reliable detector.
2. **Positional ingredient indices → `FORMAT_VERSION`.** Snapshot and store map data to
   ingredients by position. Adding/removing/reordering any `persist` attribute, or any
   upstream change to the salsa struct set, shifts them — bump `FORMAT_VERSION` in
   `cide_persist.rs` and say why in its ledger comment. A merge that changes queries and
   does not bump it produces snapshots that restore *wrong data with no error anywhere*.
3. **The two-repo config contract.** `cide.diskIndex.dir`, `cide.diskIndex.lru.{fileItemTree,
   blockItemTree,crateDefMap,blockDefMap}`, and `cachePriming.enable: false` have one
   producer (cide's `cide_lsp::config::rust_analyzer_options`) and one consumer (this repo's
   `config.rs`). A rename on either side does not error — the fork silently degrades to its
   defaults, which looks exactly like the feature working. Move both sides in one review.
4. **The idle save runs BEFORE GC and the LRU sweep** in `main_loop.rs`. A memo resident in
   the snapshot shallow-verifies on restore; one evicted first comes back from the disk tier
   with an older `verified_at` and is dropped to recompute (the salsa side refuses the
   deep-verify road — soundness, see `../salsa/CLAUDE.md`). Reordering these blocks costs
   warm starts seconds-to-minutes and nothing ever errors. Measured both ways; the harness
   deliberately keeps the worst-case order as a regression sentinel.
5. **FileId is VFS interner insertion order.** The restore pre-seeds the fresh `Vfs` from the
   snapshot's id→path table so persisted FileIds line up by construction; the scan then
   hash-compares and the `Finished` hook reconciles deletions. Any upstream change to VFS
   loading order or interning must be checked against `cide_persist`'s module docs.
6. **The salsa pin.** Upstream moving to a newer salsa is the expensive event: the sibling
   fork must be ported FIRST (`../salsa/CLAUDE.md` has the protocol — it has **no shared git
   history with upstream salsa**), and the patched version must match what upstream's
   manifest asks for. Do not merge an upstream that bumps salsa until the sibling is ready.

### Gates after a merge, in order

```sh
cargo fmt --all --check
cargo test -p base-db -p hir-def -p hir-ty -p rust-analyzer --lib   # ~1650 tests
(cd ../salsa && cargo test --features persistence)                   # the other half
cargo build -p rust-analyzer
# roundtrip with oracle, small corpus (any small cargo project + sysroot):
target/debug/rust-analyzer -q analysis-stats --skip-mir-stats --skip-data-layout \
  --skip-const-eval --skip-lowering --skip-lang-items --disable-build-scripts \
  --disable-proc-macros --persist /tmp/ra.snapshot <some-small-project>
# then the LSP twice-through: run the server against a project with
# RA_LOG=rust_analyzer::cide_persist=info and cide.diskIndex.dir set in
# initializationOptions, initialize + shutdown twice; the first run must log
# `disk index saved`, the second `disk index restored files=N` then a clean save.
# Zero panics is the bar.
```

Then a release build and the same roundtrip on a big corpus (cide's own workspace is the
reference; historical numbers live in cide's README M25) — the transitive-closure panic
(invariant 1) often only shows at scale.

### Deliberately absent — do not restore during a merge

The **symbol index** does not persist (cide never sends `workspace/symbol`; SyntaxNodePtr
offsets go stale silently). **Inference** does not persist (the `rustc_type_ir` wall,
documented in `hir-ty/src/db.rs`). The **meta file stays JSON** (human-inspectable on
purpose; only the snapshot body and store values are MessagePack). CRLF files re-read as
changed on restore (recorded coarseness; Linux makes it a rounding error). If upstream ships
its own persistence: cide's fork-side work retires and the config/packaging pipe survives —
that outcome is a win, not a conflict to resolve in the fork's favour.

---

## AI Policy

Follow `AI_POLICY.md`. In particular:

- Do not use AI to author issue/PR comments or replies to maintainers.
- Do not autonomously open issues or pull requests.
- Do not author code for issues labeled both `E-easy` and `E-has-instructions`.
- The human contributor must understand the changes and disclose AI use as required by the policy.


## Repository Guides

- Architecture and crate ownership: `docs/book/src/contributing/architecture.md`
- Rust style: `docs/book/src/contributing/style.md`
- Testing conventions and fixture syntax: `docs/book/src/contributing/testing.md`
- Contributor workflows: `docs/book/src/contributing/README.md`
- AI restrictions: `AI_POLICY.md`

Read the relevant sections before making architectural, generated-code, protocol, or test-harness changes.

## Change Workflow

- Find the nearest existing implementation and its tests before adding new code.
- Extend existing helpers and test harnesses instead of creating parallel abstractions.
- Keep changes focused and prefer the smallest change that fits the existing design.
- When fixing a bug, add the smallest fixture that reproduces it and test the behavior through the existing interface.

## Scope and Dependencies

- Treat new `pub` items, public re-exports, and Cargo dependencies as architectural changes, not routine implementation details.
- Prefer keeping functionality inside the crate that owns the relevant data.
- Be conservative with crates.io dependencies. Reuse existing dependencies or `stdx`; do not add small helper crates without strong justification.

## Key Invariants

- User-provided Rust code, malformed syntax, broken builds, and proc-macro failures must not cause ordinary IDE features to panic.
- Assert invariants liberally. For impossible conditions from which the server can recover, prefer `stdx::never!` or `stdx::always!` and return a safe fallback instead of panicking.

## Testing

- Many feature tests use Rust-code fixtures and `expect-test` snapshots. Follow the nearest existing test helper and fixture convention rather than introducing a new test harness.
- Before planning or writing fixture-based tests, review `docs/book/src/contributing/testing.md` for fixture annotations, `minicore`, and multi-file/multi-crate syntax.
- Keep Rust fixtures minimal; remove syntax unrelated to the behavior under test.
- Use unindented multiline raw strings, matching nearby tests.
- For regressions, first reproduce the failure with a focused test, then implement the fix.

## Generated Code

- Generated files are committed. Edit the generator rather than generated output.
- Run `cargo xtask codegen` after changing grammar, generated AST definitions, configuration schemas, or other codegen inputs.
- After adding parser inline tests (`// test name`), run `cargo test -p xtask`, update the relevant expectations, and inspect the generated diff.

## Validation

- Start with the narrowest relevant test: `cargo test -p <crate> <test-name>` or `cargo test -p <crate>`.
- After Rust changes, run the affected crate's tests and `cargo clippy -p <crate> --all-targets -- --cap-lints warn`; broaden validation when the change crosses crates.
- Use `cargo lint` to run Clippy on all workspace targets.
- Run `cargo xtask tidy` for repository-wide structural or generated-code changes.
- When updating snapshots with `UPDATE_EXPECT=1`, inspect the expectation diff rather than accepting it blindly.
- Use `RUN_SLOW_TESTS=1 cargo test` when the affected area has slow tests.

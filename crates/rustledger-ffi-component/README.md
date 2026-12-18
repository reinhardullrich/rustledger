# rustledger-ffi-component

Rustledger embedding as a **WASI Preview 2 / Component Model** component,
replacing the hand-rolled JSON-RPC wire shape of `rustledger-ffi-wasi`. Part of
the WASI-p1 → p2 migration ([#1384](https://github.com/rustledger/rustledger/issues/1384)).

`wit/world.wit` is the single source of truth for the wire shape; `src/lib.rs`
and `src/convert.rs` implement the `rustledger` world's exports. The contract
is `rustledger:ledger@9.x`; the `package` line of `world.wit` gives the exact
version. The component reports `9.1` at runtime. All
numeric query cells use `number(string)`, including counts and whole values.
Budget rows and totals expose usage as an optional exact string. Regenerate
host bindings and accept decimals and fractions such as `(1 / 3)` for numeric
strings. The two annualized return estimates still use floating point.

## New in 9.1

Regenerate bindings to use [session.performance](../../docs/commands/report.md#daily-portfolio-performance).
The operation accepts one JSON request and returns an exact report or an error.
Omit `currency` to use the journal's first `operating_currency`. The `cash`
list opts additional symbols such as USDT into cash treatment and FX routing.
Standard fiat currencies already qualify.
The session checks booking and validation first. The existing `returns` operation
keeps its since-inception interface.

## Migrating to 9.0

Regenerate bindings. Pass the ordered checks field of ledger-options back
when creating a session from entries. Each pair holds a module name and an
optional configuration. Raw built-ins still use raw-plugins. Use an empty list
when no checks were declared. Replay uses the same host permissions as loading
text. A date field accepts only a calendar date. Supply the execution instant
separately in executed_at.

A file session includes host-requested checks in its ordered configuration.
Pass that configuration back once when rebuilding the journal. Both PRINT
and session formatting preserve it. Each precision list accepts one entry
per currency with at most 1,000,000 decimal places. Declared overrides and
resolved display settings can differ.

Supply every required file to the loader. Missing files, empty include globs,
include cycles and denied paths prevent financial queries and journal export.
A repeated include of an already loaded file reports the duplicate and
counts its entries once. A pasted string cannot resolve other files.
Negative costs and explicit zero quantities at a stated cost block booking.
Use the diagnostic location to correct the input before replay.

## Migrating to 8.0

Regenerate bindings from `wit/world.wit`. Metadata now distinguishes text, accounts,
currencies, tags, links and dates. The order of metadata keys is deterministic
when rebuilding entries. Preserve the posting flag and the cost merge marker
when converting an entry. Both date filters, both clamps and session duplicate
checks now return a result. Handle the error before using any output.

Use a Rust session for financial reports. A blocked load returns diagnostics
and an empty entry list. Check the errors before using the result. A session
created from an entry list validates the complete journal and books it again
in canonical order. Use `from-entries-with-options` to preserve the account
roots, booking method and processing rules. Filter a report on the session
that owns the full history. A partial input may lack a required purchase or
the other leg of a transfer.

Read `session.info().errors` even when a query succeeds. An incorrect
balance, an unopened account or a currency restriction can still need
attention. A failed balance assertion (`E2001`) blocks returns, budgets
and period summaries (`clamp`). Duplicate openings or closings block both
queries and reports. The typed API rejects negative posting prices.
Preserve generated `lot_check` metadata when correcting a purchase.
The loader checks the derived lots before rebooking. Checks with the same
native implementation and configuration run once, even under aliases.
An explicit `python:` prefix selects a separate runtime.

`session.format` writes the same journal options as `PRINT`.
If the input contains generated balance adjustments, Rust verifies each
one, keeps the original pad instructions and regenerates the adjustments
when needed. An edited or repeated generated adjustment fails validation.

Import proposals can contain blank postings. Compare them against a valid
session, then let Rust book the approved journal before using it for reports.

The `use_total_cost_lot_matching` option preserves a matching sale's stated
total alongside the unit cost. Pass the setting from `info()` to `builder`
and `format`. Both settings require the exact unit cost times the absolute
quantity to equal the total. Record any rounding difference separately.

## Status

- **Workspace member**, not on crates.io (`publish = false`) — but it *is*
  released: the built wasip2 component is shipped as a prebuilt `.wasm` artifact
  on GitHub releases (v0.16.3+).
- **The full export surface is implemented and builds as a real wasip2
  component**, across five interfaces: `ledger` (load / validate / query / batch
  + their `-file` variants, plus a stateful `session` resource), `builder`
  (create / create-batch / filter / clamp / query-entries), `util` (types /
  is-encrypted / get-account-type), `format` (source / file / entry / entries /
  loaded), `importer` (identify / infer / extract). It imports one host
  interface, `host` (`decrypt`, for encrypted ledgers).
- Exports reuse `rustledger-ffi-wasi`'s loader/query/ops logic via shared
  helpers; the core→WIT conversion lives in `src/convert.rs` (core directives
  map straight to WIT — there is no JSON DTO middle layer).
- **Parity-tested** by `rustledger-ffi-component-tests`: it instantiates the
  built component in a wasmtime host (typed `bindgen!`, no JSON-RPC) and asserts
  agreement with the reused `rustledger-ffi-wasi` path.
- **The default rustfava backend** — rustfava loads this prebuilt wasip2
  component as its primary embedding path
  ([#172](https://github.com/rustledger/rustledger/issues/172) /
  rustfava [#183](https://github.com/rustledger/rustfava/pull/183), Phase 4).
  The JSON-RPC (wasip1) surface of `rustledger-ffi-wasi` was removed in Phase 5
  ([#1419](https://github.com/rustledger/rustledger/issues/1419)), which is now
  complete; `rustledger-ffi-wasi` is retained slimmed as shared FFI-support
  helpers (loader orchestration + WIT-input construction + `compute_directive_hash`).

```bash
# the wasip2 target lives in the default dev shell (flake.nix)
cargo build -p rustledger-ffi-component --target wasm32-wasip2
wasm-tools print target/wasm32-wasip2/debug/rustledger_ffi_component.wasm | head -1   # => (component …

# validate / regenerate the contract directly
wasm-tools component wit crates/rustledger-ffi-component/wit/world.wit
wit-bindgen rust crates/rustledger-ffi-component/wit/world.wit --out-dir /tmp/g
```

## Scope covered

**Read surface** (`interface ledger`) — `version`, `load`, `validate`, `query`,
and their `-file` variants. `load` takes `load(source, filename, expand-pads)`:
the `filename` is recorded as the directives' source location (pass `<stdin>` if
unknown), and `expand-pads` (bool, #1628) opts into materializing `pad`
directives into synthesized `Padding` transactions. Translated 1:1 from
`types/output.rs`: `amount`,
`cost-number`, `cost`, `meta`/`meta-value`, `posting`, all 12 `directive` cases,
`error`, `plugin`, `source-include`, `ledger-options`, `position`,
`column-info`, `query-value`, and the load/validate/query result records.

**Construction & transformation** (`interface builder`) — `create` /
`create-batch` (from `types/input.rs`: `input-cost` = `cost` + the `merge`
average-cost marker, `input-posting`, 12 `input-directive` cases; both fallible,
batch all-or-nothing per the handler) plus `filter` / `clamp` over a date window
(`entry.filter` / `entry.clamp`). Reuses `amount`, `cost-number`, `meta-value`;
input metadata is user key/values only (source location is assigned on load).

`clamp` preserves the source provenance (`filename`/`lineno`) of in-window
directives — it routes through the shared, meta-preserving `commands::clamp` and
matches its outputs back to the original WIT directives. Only the *synthesized*
opening-balance/summary boundary transactions get synthetic source locations.

`query-entries` runs a typed BQL query directly against an already-loaded
directive set — the counterpart to `filter`/`clamp`. The embedder passes the
complete journal for rebooking instead of source text, so there is
no re-parse and no re-render to beancount text. It runs with DEFAULT ledger
options (#1766); prefer `session.from-entries-with-options` + `session.query`,
which carries the ledger's own account roots.

**Batch** (`interface ledger`) — `batch` / `batch-file` (`query.batch`): load
once, run several queries.

**Session** (`interface ledger`, `resource session`) — a stateful, typed handle
to a loaded, booked ledger held inside the component. The host constructs one
(`constructor(source)`, the static `from-file(path, …)`, or — for a directive
set the host already holds — `from-entries` / `from-entries-with-options(entries,
options)`, the latter carrying the ledger's options so `query` classifies with
its `name-*` roots, 3.7.0/#1766), then runs
`info` (materialize the load result once), `account-type`, `query`, `filter`,
`clamp`, `dedup` (flag import candidates that duplicate a held entry) and
`format` (render the held entries with the ledger's display precision)
against the *held* ledger. Because the booked core directives stay inside the
component, these calls re-use the parse/booking with no re-parse and no
re-render — where the free `load`/`query`/`clamp` functions re-parse `source`
(or force the host to re-serialize entries to text) on every call, and operating
on the held core directives also avoids round-tripping through the host's
directive representation.

**Util** (`interface util`) — `types` / `is-encrypted` / `get-account-type`
(`util.types` / `util.isEncrypted` / `util.getAccountType`).

**Format** (`interface format`) — `format-source` / `-file` / `-entry` /
`-entries` / `-loaded`; the entry variants reuse the builder input conversion +
`canonicalize_directives`.

**Importer** (`interface importer`) — `identify` / `infer` / `extract`: the
`rledger extract` engine over statement bytes the host passes in.

## Modeling decisions (and what the translation surfaced)

1. **`cost` is defined once and reused for posting cost *and* position cost.**
   The consistency that #1399 had to enforce by hand + review is now structural
   — `cost.number` is one `cost-number` variant everywhere, by construction.

1. **`meta-value` is a closed, non-recursive variant.** The JSON DTO types user
   metadata as arbitrary `serde_json::Value`, but it is only ever produced from
   `MetaValue` — a finite set (text / number / bool / amount / null) with no
   nesting. So the "recursive meta-value" risk flagged in the plan does **not**
   exist on this side; it maps cleanly.

1. **The Component Model forbids recursive types.** Verified: `wasm-tools`
   rejects a `query-value` that contains itself, even through a `list`. The only
   self-referential query cells — BQL `object` (map of cells) and `set` (list of
   cells) — are therefore carried in a single, clearly-named `json(string)`
   escape-hatch case rather than awkwardly flattened. Every other cell is fully
   typed; `object`/`set` are rare in real query output. `metadata` stays typed
   because its values are already flat strings. **This is the one place WIT
   can't fully express the JSON shape** — the key finding of Phase 1.

1. **Per-result `api_version` dropped in favor of a `version()` func.** Under a
   versioned WIT contract the wire shape *is* the version; stamping an
   `api_version` string onto every response is a JSON-RPC-ism. `version()`
   remains for runtime negotiation.

1. **Maps → ordered `list<tuple<...>>`.** WIT has no map type; `Meta.user`,
   `display_precision`, `inferred_tolerance_default` become key/value lists
   (which also preserves source order).

## Known gaps / remaining work

- ~~**Metadata fidelity:** numeric metadata surfaces as `meta-value::text`.~~
  **Resolved** in Phase 5 (#1419): the component now converts core directives
  straight to WIT (`directive_from_core`), reading the typed `MetaValue` directly
  instead of the stringified JSON DTO — so numeric metadata is now a typed
  `meta-value::number`.
- **Broaden parity coverage** (all exports; field-level diff) and wire the
  component-build step + an end-to-end `load-file` parity test into CI ([#1402](https://github.com/rustledger/rustledger/issues/1402)).
- ~~**Phase 5** — deprecate then remove the JSON-RPC (wasip1) surface and the
  shared `Directive → JSON` DTO.~~ **Done**
  ([#1419](https://github.com/rustledger/rustledger/issues/1419)): the JSON-RPC
  surface and the DTO are gone, the component converts core directives straight
  to WIT (`directive_from_core`), and `rustledger-ffi-wasi` is retained slimmed
  as shared FFI-support helpers (FFI glue kept out of core `rustledger-loader`).
  Phase 3 (release artifact) and Phase 4 (rustfava migration — now the default
  backend) were already done; with Phase 5 complete the
  [#1384](https://github.com/rustledger/rustledger/issues/1384) plan has no open
  phases.

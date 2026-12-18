# Rustledger for personal investment accounting

This experimental fork of [Rustledger](https://github.com/rustledger/rustledger)
keeps a local text journal and uses exact arithmetic for double-entry accounting.
The goal is to answer three questions across several brokers and currencies.

- What did I own on a given date?
- How much did I earn over a chosen period?
- Which trades, prices and statements explain the result?

**Start with a copy of your journal.** This fork changes how transactions
balance and how numbers are stored and exchanged. Build it from this repository.
The [original README](https://github.com/rustledger/rustledger/blob/8c06823b06b73eedb7115ba9382954692e27fa5b/README.md)
describes upstream packages, compatibility and benchmarks.

[Try an example](#try-an-example) · [Compatibility](#compatibility) ·
[Checks](#checks) · [Plans](#plans) · [Command reference](docs/commands/index.md)

## Why change the arithmetic?

Buy three shares for €100 in total. The cost of each share is exactly €100/3.
Storing €33.33 per share would leave one cent unaccounted for. Sell one share
for €40 and the gain is exactly €20/3. The two remaining shares still carry
€200/3 of cost. A report can show €6.67 while the journal keeps the exact
gain.

The fork uses one Rust type, [`Number`](crates/rustledger-core/src/number.rs),
for quantities, prices, costs and gains. It selects a compact decimal, an
arbitrary-precision decimal or a reduced fraction at runtime. A recurring
fraction survives booking, journal export and reload. Callers use the same
arithmetic in all three cases.

A transaction must balance exactly in each currency after accounting for
costs and prices. If a broker's figures disagree, check for missing fees or
incorrect amounts first. For a confirmed rounding difference, add an empty
posting to an account such as `Expenses:Rounding` on that transaction.
Rustledger calculates the exact difference. The posting stays visible in
the journal.

## Try an example

With [rustup](https://rustup.rs/) and a stable Rust toolchain installed,
build the command-line program from source. This build omits the optional
Python and WebAssembly plugin runtimes.

```sh
git clone https://github.com/reinhardullrich/rustledger.git
cd rustledger
cargo +stable build --locked --release -p rustledger --bin rledger --no-default-features
```

Save this as `shares.bean`. Double braces give the **total** purchase cost.
The blank income posting asks Rustledger to calculate the gain. The last
line checks it independently.

```beancount
2026-01-01 open Assets:Broker XYZ "FIFO"
2026-01-01 open Assets:Cash EUR
2026-01-01 open Income:Gains EUR

2026-01-02 * "Buy three shares for EUR 100 in total"
  Assets:Broker   3 XYZ {{100 EUR}}
  Assets:Cash  -100 EUR

2026-01-03 * "Sell one share for EUR 40"
  Assets:Broker  -1 XYZ {} @ 40 EUR
  Assets:Cash    40 EUR
  Income:Gains

2026-01-04 balance Income:Gains (-20 / 3) EUR
```

```sh
./target/release/rledger check shares.bean
./target/release/rledger query -f json shares.bean \
  "SELECT number, currency WHERE account = 'Income:Gains'"
```

The check passes. The query returns `["(-20 / 3)", "EUR"]` as its only row.
The negative sign records a credit to income. Run
`./target/release/rledger query shares.bean "PRINT"` to see the inferred
posting and the exact cost per share.

## What else changed?

- **[Timed trades and transfers](docs/guides/timed-transfers.md).** Order
  executions in UTC down to a nanosecond. Record a departure and one receipt
  in a single transaction. A daily report can show assets still in transit
  at year-end in one timezone and already received in another.
- **Holdings and gains.** Lot merges and average costs are calculated separately
  for each broker account. Position sums replay trades in booking order even
  when a subquery sorts them differently. Holdings show open long and short
  positions separately. A warning flags discrepancies between the quoted
  price and the booked gain on simple sales and short covers.
- **Imports.** [`extract`](docs/commands/extract.md) checks currency markers
  and digit grouping in CSV amounts, preserves precise OFX amounts and can
  import saved SimpleFIN feeds. Existing transfer links survive re-import.
- **Reconciliation.** [`verify`](docs/commands/verify.md) compares journal
  entries with a statement. [`settle`](docs/commands/settle.md) previews the
  links it would add and writes them only with `--write`. Both commands are
  experimental. A failed balance assertion on the account during the statement
  period blocks settlement even if the closing total agrees.
- **Editing.** The internal [journal editing library](docs/reference/adr/0014-format-preserving-edits.md)
  can change one entry while preserving the surrounding text.

## Compatibility

- **Journals.** The text journal remains the source of truth. Legacy tolerance
  settings cannot waive an imbalance. `STRICT` still names a lot selection
  method. Rebuild binary caches from journal text.
- **Reports and exports.** Use journal text for re-import. JSON queries return
  exact numeric cells as strings. Spreadsheet CSV rounds currency amounts to
  their display precision, so tiny amounts may appear as zero. Annualized
  returns and XIRR are numerical estimates for reports.
- **Read-only plugins.** Only the Rust engine books transactions. Native,
  Python and WebAssembly checks can return diagnostics. If a journal plugin
  proposes any change, `PLUGIN_WRITE` blocks reports and queries. Write opens,
  prices and account names explicitly. See [the plugin policy](docs/reference/plugins.md).
- **Integrations.** The Rust API replaces `Decimal` with `Number`. Python
  plugins receive `fractions.Fraction` for ledger amounts. Plugin interfaces
  and WebAssembly bindings have changed. See the [migration notes](changelog.d/breaking/exact-numbers.md)
  and [accounting fixes](changelog.d/fixed/local-precision-and-settlement.md).

## Checks

At [`c1c2059919b`](https://github.com/reinhardullrich/rustledger/commit/c1c2059919b486e3475df22e21cacae2e2f95603),
2,181 selected Rust tests passed across the query engine, importer and CLI.
Separate checks compared 1,440 arithmetic results with Python fractions.
The last run covered a subset of the workspace and omitted the optional
WebAssembly fixtures.

A synthetic run repeated 50,000 cycles of two purchases and two FIFO sales.
Each trade moved 0.00010001 BTC and cost €0.0001 in fees. The purchase prices
were €10,000 and €12,000 per BTC. Both sales used €14,000 per BTC.
All 200,000 trades reconciled to **€30,003 gross gain, €20 fees, €29,983 net
cash increase and zero BTC**. Each cycle held at most two lots at once.

These commands run three focused regression suites from the repository root.

```sh
cargo +stable test --locked -p rustledger-core --test number
cargo +stable test --locked -p rustledger-loader --test exact_numbers
cargo +stable test --locked -p rustledger-query --test sum_position_average_realized
```

## Plans

The next goal is a single public Rust API for the command line, a separate
graphical interface and scripts. The first storage adapter will use local
text files. A future database adapter should pass the same accounting tests.

The first complete workflow should let a user import a trade, open its
supporting statement, preview a correction, apply it and undo it. A report
should show how the correction affects holdings and returns for a selected
period across brokers.

Later work includes editable report definitions, Python tools for price
downloads and a way to trace each reported value back to its source.
Encrypted document storage, multi-device access and optional AI assistance
for reviewing proposed changes are longer-term goals.

## Relationship to upstream

Thanks to the Rustledger contributors for the parser, booking engine, query
language and tools this project builds on. This fork uses AI-assisted development.
We welcome feedback on individual fixes and can prepare small, independent
patches if the upstream maintainers are interested. The [arithmetic tests](crates/rustledger-core/tests/number.rs)
and [lot accounting examples](crates/rustledger-query/tests/sum_position_average_realized.rs)
are useful starting points.

[GPL-3.0-only](LICENSE)

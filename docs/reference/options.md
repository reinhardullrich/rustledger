---
title: Options Reference
description: Beancount file options
---

# Options Reference

Options configure beancount behavior and are specified in your ledger file.

## Syntax

```beancount
option "name" "value"
```

## Common Options

### title

Display title for the ledger.

```beancount
option "title" "Personal Finances 2024"
```

### operating_currency

Primary currency for reports.

```beancount
option "operating_currency" "USD"
```

Multiple currencies:

```beancount
option "operating_currency" "USD"
option "operating_currency" "EUR"
```

### name_assets / name_liabilities / name_equity / name_income / name_expenses

Rename root account categories.

```beancount
option "name_assets" "Actifs"
option "name_liabilities" "Passifs"
option "name_equity" "Capitaux"
option "name_income" "Revenus"
option "name_expenses" "Dépenses"
```

## Booking Options

### booking_method

Default booking method for reducing positions.

```beancount
option "booking_method" "FIFO"
```

Values:
| Method | Description |
|--------|-------------|
| `STRICT` | Exact lot match required (default) |
| `STRICT_WITH_SIZE` | Like STRICT, but exact-size matches accept oldest lot |
| `FIFO` | First-in, first-out |
| `LIFO` | Last-in, first-out |
| `HIFO` | Highest-in, first-out (highest cost lots reduced first) |
| `AVERAGE` | Average cost |
| `NONE` | No booking |

The values are case-sensitive, as in beancount and as an `open` directive's booking method is (P0025): `"fifo"` is `E7002`, the option keeps its previous method, and `rledger query` and `rledger report` refuse to answer when that method is not the one the ledger asks for (see [rledger query](../commands/query.md#when-it-refuses-to-answer)).

### use_total_cost_lot_matching

When enabled, a sale from one lot keeps the stated total in the booked cost.
The unit cost times the number of units sold must always equal that total exactly.
A rounded figure cannot select a lot. Use its date or label to identify it.


### Account-name options

These options name an account as a **leaf under a root**, as beancount defines
them: the value is joined onto the equity root (`name_equity`, `Equity` by
default), so write the part after the root.

```beancount
option "account_previous_balances" "Opening-Balances"   ; -> Equity:Opening-Balances
option "account_previous_earnings" "Retained-Earnings"  ; -> Equity:Retained-Earnings
```

| Option | Used for | Default leaf |
|--------|----------|--------------|
| `account_previous_balances` | Contra account of opening balances (`FROM ... OPEN ON`) | `Opening-Balances` |
| `account_previous_earnings` | Income and expenses before the period (`OPEN ON`) | `Earnings:Previous` |
| `account_previous_conversions` | Conversion residual before the period (`OPEN ON`) | `Conversions:Previous` |
| `account_current_earnings` | The period's income and expenses (`CLEAR`) | `Earnings:Current` |
| `account_current_conversions` | The period's conversion residual (`CLOSE`, and a `report` date window) | `Conversions:Current` |
| `account_unrealized_gains` | Unrealized gains (under `name_income` in beancount) | (none) |

A ledger that renames its equity root gets the defaults under that root:
`option "name_equity" "Eigenkapital"` makes `Eigenkapital:Opening-Balances`.

rustledger used to document and require full names here
(`"Equity:Opening-Balances"`). Such a value resolves as beancount resolves it,
the root joined on (`Equity:Equity:Opening-Balances`), and raises
[E7010](errors.md#e7010-account-option-written-as-a-full-name) with the leaf to
write instead.

## Display Options

### render_commas

Use commas as thousand separators.

```beancount
option "render_commas" "TRUE"
```

Where separators appear depends on whether the consumer has a **grammar**. A
Beancount reader does — grouped numerals are part of the syntax, so every
conforming reader accepts them. A CSV or JSON consumer does not: a separator
forces the field to be quoted and is then rejected by ordinary decimal parsers.

| Surface | Separators? |
|---------|-------------|
| `report`, `query` — text | yes, when the option is set |
| `report`, `query` — `--format csv` / `json` | **never** — machine interchange with no grammar |
| `query --format beancount` | yes — ledger text, same as `format` (matches Beancount's `print`) |
| `format` (the file on disk) | when the file's ledger declares them, see below |
| Editor format-on-save (LSP) | same rule as `format` |

The CSV/JSON row is absolute: it outranks both the option and any per-commodity
declaration, because the reason there is the consumer's missing grammar rather
than the ledger's preference.

Why presentation is the ledger's to declare at all, and where that stops, is
recorded in [ADR-0008](adr/0008-presentation-is-ledger-declared.md).

### Separators in the ledger file itself

`rledger format` finds the ledger a file belongs to and honors its
declarations:

```console
$ rledger format postings.beancount
  Assets:Local    1,234,567.89 IQD
```

It looks for the nearest root journal at or above the file — `main.beancount`,
`ledger.beancount`, `journal.beancount`, `index.beancount` and their `.bean`
spellings, nearest first — but never above the file's project: the nearest
`.git`, `.hg` or `.jj` directory strictly below `$HOME`, or, with none, only
the file's own directory. That is the same rule the language server uses for a
file outside every workspace folder (inside one, the server searches up to
that folder), so a file formats the same on save as it does in a pre-commit
hook. A root above that bound is used only when you name it: `--ledger` here,
`journalFile` in the editor. This matters because `format` is otherwise a per-file text transform: it cannot see
an `option` or `commodity` directive that sits in the root while the postings
sit in an `include`d file.

Discovery is a guess, so it is checked: a discovered ledger governs a file only
if it actually `include`s it. A scratch file or vendor export sitting beside
your journal is left alone.

| Flag | Effect |
|------|--------|
| *(none)* | Use the nearest root journal, within the file's repository (or its own directory), that includes this file |
| `--ledger <ROOT>` | Use exactly this root, and apply it to every file listed |
| `--no-ledger` | Do not look for a ledger; format from the file's bytes alone |

`--ledger` names *where the declarations live*, not what style to use, and it
is obeyed without the containment check — you pointed at it. Use it when the
root is somewhere discovery will not look, or to be explicit in CI. Use
`--no-ledger` where output must depend only on the file's own content, whatever
surrounds a checkout.

A grouped file is *canonical* for a ledger that asked for grouping, so
`format --check` accepts it and formatting stays idempotent. A ledger that
declares nothing is unaffected by any of this, which bounds the blast radius of
discovery: only a ledger that asked for separators can get them.

**In an editor**, the language server applies the same rule without any flag
(see [Root journal](https://github.com/rustledger/rustledger/tree/main/crates/rustledger-lsp#root-journal)
in the LSP README):
format-on-save, range formatting, and the *Align Amounts* command all group
when the ledger asks. It resolves the root from its own configuration or
workspace rather than by walking up from the file, but the fallbacks match — a
buffer no journal includes is left alone, and so is anything formatted before
the ledger has finished loading (formatting still works rather than blocking on
it).

The server's search reads files to find a root that `include`s the open one,
so it is capped, by two settings:

| Setting | Default | Range |
|---------|---------|-------|
| `rootSearchMaxFiles` (`rustledger.rootSearchMaxFiles`) | 512 files | 1 to 100,000 |
| `rootSearchMaxBytes` (`rustledger.rootSearchMaxBytes`) | 64 MiB | 1 byte to 1 GiB |

They change how much the search reads, never how far up it looks: there is no
setting that widens it. `journalFile` (`rustledger.journalFile`) is the only way
to use a root above the bound.

### Per-commodity declarations

`render_commas` is the ledger-wide default; a commodity can override it:

```beancount
option "render_commas" "TRUE"

2020-01-01 commodity IQD          ; grouped: amounts run to 10 digits
2020-01-01 commodity USD
  render_commas: FALSE            ; not grouped: amounts are 2-4 digits
```

This is the same metadata mechanism as `precision:`, resolved by the same
tiers — amount-scan inference, then the global option, then commodity
metadata. Beancount ignores metadata keys it does not recognize, so a ledger
carrying this still round-trips through Beancount and Fava.

A commodity's declaration reaches every surface the global option does —
`report` and `query` text as well as `format`. It does **not** override the
surface rules in the table above: a commodity declaring `render_commas: TRUE`
is still written unseparated to CSV and JSON, because suppression there is
about the consumer's lack of a grammar, not about the ledger's preference.

Groups are three digits, which is all the parser accepts. Other conventions
(Indian lakh grouping, for instance) would need a grammar change first — the
formatter must never emit text its own parser rejects.

### Exact balances and broker rounding

Every transaction must balance exactly in each weight currency. Check a statement
difference for a missing fee, a wrong price or a missing transaction. If the broker
rounded the cash amount, open a rounding account once and add a blank posting on
the specific transaction.

```beancount
2025-01-01 open Assets:Broker XYZ
2025-01-01 open Assets:Cash EUR
2025-01-01 open Expenses:Rounding EUR

2025-01-02 * "Broker statement"
  Assets:Broker  3 XYZ {3.333 EUR}
  Assets:Cash  -10.00 EUR
  Expenses:Rounding
```

The cost is 9.999 EUR. The blank posting receives 0.001 EUR. Without that
posting the transaction fails with E3001. A blank posting accepts the entire
difference, so only add one after checking the cause. Specify a currency on
each blank posting if different currencies have separate differences.
Only one unknown amount can be solved per currency. If a sale has both a
gain and a rounding difference, supply one of the two amounts.

The parser still recognizes legacy tolerance options and `~` annotations.
They never relax a check or change an inferred number. A balance mismatch
always uses E2001. The `account_rounding` option never inserts postings.


## Plugin Options

### plugin_processing_mode

Whether the load adds beancount's built-in plugins to the ones the file declares.

```beancount
option "plugin_processing_mode" "raw"
```

Values:

- `default`: Normal processing. Pads are padded, `balance` assertions are checked, `document` files are looked for, `option "documents"` directories are searched, and `check --auto` adds its plugins.
- `raw`: Only the plugins the file declares run, as in beancount. A `pad` pads nothing and is never reported unused (`E2003`) or padding a lot held at cost (`E2005`). A `balance` is not checked (`E2001`). A `document`'s file is not looked for (`E8001`). No documents are discovered, and `--auto` adds nothing. The rest of validation still runs: the accounts these directives name, a balance's currency, and duplicate balance assertions (`E2006`).

  Every surface follows `raw`: `check`, `query`, `report`, `lint`, the LSP, and the WASM and FFI validation and queries. None of them adds a pad's padding to its account, as `bean-query` adds none in `raw` mode. The one exception is the FFI's queries over entries the host hands in (`query-entries`, `session.from-entries-with-options`): the WIT options carry no mode, so they pad as the default mode does.

A raw ledger can still run one of these built-ins by declaring it, as in beancount: `plugin "beancount.ops.pad"`, `plugin "beancount.ops.balance"` or `plugin "beancount.ops.documents"` runs rledger's own padding, balance check or document discovery and check. See [beancount's own plugins](plugins.md#beancounts-own-plugins-beancountops) for what each does in either mode.

Like most options, it applies only in the top-level file; set in an included file, it is ignored (`E7009`).

Any other value is `E7002`, and the option keeps its previous mode.

## File Options

### documents

Root directory for documents.

```beancount
option "documents" "/home/user/finances/documents"
```

A relative root is relative to the ledger file. The roots are only searched
for dated files (`Account/Sub/YYYY-MM-DD.name.ext`) to turn into `document`
entries, for every account the ledger names, as in beancount; a `document`
directive's own relative path is always relative to the file it is written
in, never to a documents root. When such a path is missing but a file with
that path exists under a documents root, the E8001 error says so and names the
path to write:

```text
error[E8001]: Document file not found: ./stmt.pdf
  help: a file with that name is in documents/stmt.pdf; document paths are
        relative to the file they are written in, not to the documents
        folder, so write "documents/stmt.pdf"
```

The suggested path is relative to the file holding the directive (with `../`
when the root is outside its directory), or absolute when the two share no
directory below the filesystem root.

## All Options

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `title` | string | - | Ledger title |
| `operating_currency` | string | - | Primary currency (can specify multiple) |
| `booking_method` | string | STRICT | Lot booking method |
| `use_total_cost_lot_matching` | bool | FALSE | Keep an exact stated total on a single-lot sale |
| `render_commas` | bool | FALSE | Thousand separators |
| `name_assets` | string | Assets | Assets root name |
| `name_liabilities` | string | Liabilities | Liabilities root name |
| `name_equity` | string | Equity | Equity root name |
| `name_income` | string | Income | Income root name |
| `name_expenses` | string | Expenses | Expenses root name |
| `account_previous_balances` | string | Equity:Opening-Balances | Opening balances account |
| `account_previous_earnings` | string | Equity:Earnings:Previous | Retained earnings account |
| `account_previous_conversions` | string | Equity:Conversions:Previous | Previous conversions account |
| `account_current_earnings` | string | Equity:Earnings:Current | Current earnings account |
| `account_current_conversions` | string | Equity:Conversions:Current | Current conversions account |
| `account_unrealized_gains` | string | - | Unrealized gains account |
| `account_rounding` | string | - | Rounding errors account (accepted; inert, as in beancount 3) |
| `conversion_currency` | string | - | Currency for conversions |
| `inferred_tolerance_default` | string | inactive | Legacy currency example, checked for syntax and ignored |
| `tolerance_multiplier` | number | inactive | Checked for numeric syntax and ignored |
| `inferred_tolerance_multiplier` | number | inactive | Deprecated and ignored after syntax checking |
| `infer_tolerance_from_cost` | bool | inactive | Ignored because every cost must match exactly |
| `use_precise_interpolation` | bool | inactive | Ignored because interpolation is exact |
| `insert_pythonpath` | bool | FALSE | Accepted for compatibility; no effect in rledger |
| `display_precision` | string | - | Per-currency display precision (e.g. `USD:0.01`) |
| `allow_pipe_separator` | bool | FALSE | Allow pipe separator (deprecated) |
| `allow_deprecated_none_for_tags_and_links` | bool | FALSE | Accepted for compatibility; no effect in rledger (deprecated, `E7004`) |
| `documents` | string | - | Documents root directory |
| `plugin_processing_mode` | string | default | Plugin mode |
| `plugin` | string | - | Read-only (`E7005`); use the `plugin` directive |
| `filename` | string | - | Source filename (read-only, auto-set) |
| `long_string_maxlines` | any | 64 | Max lines for long strings (accepted; inert, as in beancount 3) |

A bool option reads `TRUE` / `FALSE` (any case) and `1` / `0`, plus the other words beancount accepts; an unrecognized word reads as false with warning [E7011](errors.md#e7011-unrecognized-boolean-option-value). `experiment_explicit_tolerances` and `use_legacy_fixed_tolerances` are not options (`E7001`), as in beancount 3.

## Example Configuration

```beancount
; ledger.beancount

option "title" "My Finances"
option "operating_currency" "USD"
option "booking_method" "FIFO"
option "render_commas" "TRUE"

option "account_previous_balances" "Opening-Balances"

option "documents" "/home/user/finances/receipts"

plugin "beancount.plugins.auto_accounts"
plugin "beancount.plugins.implicit_prices"

include "accounts.beancount"
include "2024/*.beancount"
```

## Viewing Options

List available options:

```bash
rledger doctor list-options
```

Print options from a file:

```bash
rledger doctor print-options ledger.beancount
```

## See Also

- [Configuration](../getting-started/configuration.md) - Config files
- [Plugins](plugins.md) - Available plugins
- [doctor command](../commands/doctor.md) - List/print options

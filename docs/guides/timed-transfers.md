# Timed trades and transfers

Use a calendar date when a statement gives only a day. Use a timestamp with
`Z` or a numeric offset for a known instant. Rustledger compares instants in
UTC, down to one nanosecond. Missing fractional digits have zero value.
An offset is required even if your computer uses UTC. If you also supply
a bracketed timezone such as `+01:00[Europe/Vienna]`, its offset must agree
with the instant. A nonexistent local time is an error.

## Moving one lot between exchanges

Save this example as `move.bean`.

```beancount
option "display_precision" "BTC:0.00000001"
2026-01-01 open Assets:ExchangeA BTC "FIFO"
2026-01-01 open Assets:ExchangeB BTC "FIFO"
2026-01-01 open Assets:Cash EUR

2026-12-30T09:00:00.123456789Z * "Buy"
  event_id: "trade-a"
  execution_sequence: 42
  execution_id: "1093"
  Assets:ExchangeA  1 BTC {100 EUR}
  Assets:Cash

2026-12-31T21:30:00Z * "Move"
  transfer_id: "move-7"
  received: "2026-12-31T22:30:00Z"
  Assets:ExchangeA  -1 BTC
  Assets:ExchangeB   1 BTC

2027-01-01T00:15:00+02:00 price BTC 105 EUR
```

```sh
rledger check move.bean
rledger report move.bean balances --year 2026 --timezone UTC
rledger report move.bean balances --year 2026 --timezone Asia/Nicosia
rledger query move.bean "PRINT"
```

At the end of December in UTC, ExchangeB holds the bitcoin. In Cyprus it
left ExchangeA at 23:30 on December 31 and arrived at 00:30 on January 1.
The Cyprus report shows one bitcoin in `Assets:Transit`. Both reports use the
same purchase and €100 basis. The quote is dated December 31 in UTC and
January 1 in Cyprus.

## Ordering and identity

Use `executed_at`, `execution_sequence`, `execution_id` and `event_id` only
on transaction or price headers. A balance assertion checks the start
of a calendar day. The loader rejects execution fields on balances, other
directives and individual postings.

Timed entries sort by instant, then by `execution_sequence`, `execution_id`
and finally `event_id`. Missing sequence and execution IDs sort last.
Sequences are nonnegative integers. Digit-only execution IDs sort numerically,
then textual ones sort by their original UTF-8 bytes. The last tie-breaker is
a unique text ID. These conventions provide repeatability when the exchange
gives no finer timing. They cannot establish actual chronology across venues.
Use an execution or fill ID where available, since one order can have many fills.

A receipt takes effect before a disposal at the same instant. This lets
you sell an asset that has just arrived. The normal tie breakers still
apply between fills and between receipts. This includes immediate transfers
with or without an explicit receipt time. The loader defers withdrawals of
the incoming asset at the destination, so an earlier fill can still fund
the transfer. A quote between the two sequence numbers does not break
this dependency. The engine resolves inferred quantities before it checks
which postings need the receipt. Give tied transactions permanent IDs.

Keep each saved `event_id` when editing the journal. Timed CSV imports
write IDs, including separate IDs for identical rows in one import.
A transfer has a stable ID from `transfer_id`. Other timed entries can
use a temporary ID derived from their contents only when order is clear.
If two entries still tie after the sequence and execution ID, the loader
requires saved IDs. Duplicate IDs are an error.

To insert missing IDs into a new copy of one source file, run

```sh
rledger assign-ids move.bean --output move-with-ids.bean
rledger check move-with-ids.bean
```

Check the copy before adopting it. The command keeps comments and source
instructions. It refuses to overwrite an existing file. Ordinary reads and
reports leave source files untouched.

For a journal with includes, assign IDs across the whole journal at once.

```sh
rledger assign-ids --all-files books/main.bean --output books-with-ids
rledger check books-with-ids/main.bean
```

Choose a new directory outside the source tree. Use plain text files with
relative includes under the main file's directory. The command checks
the include tree before writing. It copies only journal files. It reserves
existing IDs across all files so identical fills get distinct IDs. Review the
assigned order of tied fills before adopting the copy. A write failure can
leave a partial output directory. The source remains unchanged.

A date-only entry keeps its calendar date in every report. Use
`execution_sequence` or `execution_id` for known order without a clock.
The loader does not assign a midnight timestamp. Within a UTC day and
directive priority, date-only receipts come first. Then come date-only
entries with explicit ordering, followed by other calendar entries in
source order and finally timed entries. A tie on explicit ordering still
requires permanent IDs. When
costed postings or transfers for the same account and commodity mix both
precisions on a day, provide consistent timing before booking.
Timed purchases retain their execution order even with a lot label or an
explicit date matching the UTC day or the date on the source timestamp.
A separate historical acquisition date remains a lot selector. A fee
expense account can be shared by unrelated timed and date-only transfers.

Booked journals carry the original fill in `lot_origin`. Keep that field,
the event IDs and the `inferred_lot`, `inferred_transfer_lots` and
`inferred_units` fields. Rustledger reselects automatic
lots and calculates inferred amounts on each load. This includes adding a
purchase, revising a cost and moving a sale or a transfer. The number in
`inferred_lot` identifies the original posting within a transaction so a
split sale can be rebooked as a unit. When correcting a time, keep the
permanent event ID. The engine updates the lot and all its copies. A
purchase cannot claim the execution of another event.
The written constraints stay fixed. For example, a sale with
`{10 EUR, 2026-01-02}` must still find a lot at that price on that day after
a correction. If no such lot remains, booking fails. Keep `selector_number`
for a per-unit constraint and `selector_total` for a total. A compound cost
needs both fields. To change an inferred selection to
a manual one, edit the selector in the original journal. A manually changed settlement
amount stays explicit. For historical edits, prefer the original journal.
Earlier booked exports without these fields cannot distinguish an explicit
selection from a computed one.

Keep the generated `lot_check` on booked sales and transfers. It checks
the group, exact basis, currency, acquisition date, label and origin of
generated lots before Rust restores selectors. Correct the purchase or
the original selector. A changed generated lot stops the load. For an
older export without this field, Rust checks the lots against fresh booking.
Use `PRINT` on the unedited journal before making historical corrections.
This check detects inconsistent data. It does not authenticate a journal.

A transfer from an average-cost pool keeps the average basis in one lot
with an unknown purchase date.

A partial selector like `{EUR}` still chooses a lot automatically. The
`selector_currency`, `selector_date` and `selector_label` fields preserve
the constraints. Keep `inferred_currency` and `inferred_extra` with
`inferred_units` on partially specified or split settlements. A calculated
zero remains in the journal so a later correction can change it. Removing
an execution time and its ordering fields converts the purchase to a
calendar entry. Keep its saved ID so all copies of the lot are updated.

The `inferred_date` field records the acquisition day assigned by booking.
It follows a corrected purchase date. To change an explicit cost date on a timed lot, edit the original journal so the saved lot origin remains consistent.
An explicit acquisition date stays fixed. Keep `source_cost_date` when an
explicit local date differed from the UTC day. Earlier exports without
these fields need the original source for reliable date corrections.

For a withdrawal against costed holdings or a purchase that covers a short,
use `{}` for automatic selection or specify the lot. To deliberately keep
an independent position without a cost, put `allow_uncosted: TRUE` below
the posting, indented as posting metadata. This records a separate
uncosted position and leaves the costed lots and their gains untouched.

## Recording a transfer

The engine reserves `Assets:Transit` under the configured asset root,
even before the first transfer. Use a separate account for manual entries
and balance adjustments. A link such as `^xfer-reference` by itself
does not make a transaction a transfer.

Use asset or liability accounts for both endpoints. Configured account
roots apply. An income, expense or equity entry is an ordinary transaction.
Pay each fee from an asset or liability account into an expense account. An automatic fee
that consumes several lots remains one instruction on reload.


Use one unique `transfer_id` containing letters, digits, hyphens or underscores.
Write the withdrawal and one equal deposit first. Supply a lot selector on
the withdrawal if necessary. Record fees after the principal. For each fee, enter a
withdrawal and an equal positive expense in the same asset. The source
must hold enough for the withdrawal and fees. A crypto fee consumes the
remaining lots after the principal, with the corresponding basis.
An explicit `{}` on a withdrawal requires costed inventory even after a
historical correction. `PRINT` preserves this requirement for both principal
and fees with `selector_empty: TRUE`. A bare withdrawal can use uncosted
inventory when there are no costed lots. Put `transfer_id` and settlement
fields on the transaction header. The loader rejects them on postings,
prices and other directives. A fatal timeline error stops booking and
appears as a located `BOOK` diagnostic in the editor and `check -f json`.
Costed withdrawals require a booking method that matches lots. An account
with booking method `NONE` can still send uncosted funds. To select only
uncosted units for the principal or a fee, use `allow_uncosted: TRUE` on
that withdrawal and omit the cost selector. The uncosted balance must
cover the withdrawal even when the account holds other lots.

A timed withdrawal or fee must have enough funds without relying on a
date-only deposit on the same UTC day. For example, a deposit dated
January 1 cannot establish that the funds were available at 00:01 UTC.
Supply the deposit time when known, or use calendar dates consistently
for that day. Earlier balances and verified pad adjustments still count.
All accounts used by a transfer, including transit and fee accounts, must be open and accept the posted currency on each day they are used. Invalid movements block reports and queries. The destination must be open on departure and accept the transferred
currency, even for pending or returned transfers. The loader also checks
the destination at receipt. For a return the intended destination only
needs to be active at departure. The departure and fees must fit the available balance, including
any earlier padding. A `pad` directive cannot adjust the transit account.

The exported `transfer_key` identifies the same movement as the
`^xfer-…` link. Keep it on both legs. It prevents a second instruction
with the same transfer ID from entering a reloaded journal. For pending
or returned transfers the outgoing transit posting carries the original
destination posting's metadata. A return to the sender has no receipt
metadata from the intended destination.

| Source instruction | Result |
| --- | --- |
| No receipt field | Both accounts change immediately |
| `received: "pending"` | Principal remains in transit |
| `received: "2027-01-01T02:30:00Z"` | Full amount arrives once |
| `returned_at: "2027-01-01T02:30:00Z"` | Full amount returns to the source |

If a recorded receipt equals departure, both accounts change together.
The booked journal keeps the supplied receipt spelling in
`transfer_received`, including a different offset for the same instant.

Use unquoted calendar dates for a transfer known only by day on both
sides. Replace the pending field in the source when the receipt or return
is known. An installment or a short receipt needs separate investigation.
One departure cannot have multiple receipts.

Delayed transfers produce two linked balanced events even if they fall on
the same reporting day. They share `^xfer-move-7` in the example. The
automatic transit account uses the journal's asset root. Keep the
`inferred_transit_open` date in a booked journal so the opening follows
the earliest departure when you edit the history. An opening you write
or redate yourself stays fixed. Each transfer
carries the source lots through transit. Only outstanding quantities
contribute to its end-of-day balance. Keep this account for generated
movements. The loader checks each receipt or return against the linked
departure, including the amount and basis. If a returns report includes
both endpoints, the asset stays in the portfolio during transit.

## Imports, reports and replay

For an integer Unix timestamp, set the CSV date format to `%s` or
`unix-s` for seconds, `unix-ms` for milliseconds, `unix-us` for microseconds
or `unix-ns` for nanoseconds. The count is relative to the UTC epoch.
The importer keeps the original value and does not infer a unit or apply
the local timezone.

For calendar CSV input, use a date format that includes a time, for example
`%Y-%m-%d %H:%M:%S%z`. A supplied numeric offset determines the instant.
Use `%Q` for an IANA name in the row, such as `Europe/Vienna`. That name
takes precedence over the import default. If a row has both a zone and
an offset, they must agree at the given instant.
For local times, set `timezone = "Europe/Vienna"` on the importer or pass
`--timezone Europe/Vienna` to `extract`. The importer retains the source text.
Without a zone it preserves the calendar day and warns. Each clocked row keeps a stable ID even before its timezone is known. When a later import resolves or changes the instant, review and correct the existing journal entry. The importer skips the duplicate and leaves the existing journal unchanged. Daylight-saving
gaps and overlaps produce row warnings and skip the ambiguous input.
A seconds field of 60 is unsupported and needs a resolved instant.
SimpleFIN uses UTC unless a zone is specified.
Bank feeds keep the posting date for reconciliation and retain supplied
instants as separate evidence.

`report --timezone` projects booked transactions and prices onto local
calendar days. UTC is the default. The loader calculates balance
adjustments on the original timeline before projecting dates. A change of
reporting timezone cannot change the amount of an adjustment. Use explicit periods, display precision,
a preserved journal revision, price set, software version and timezone rules
to reproduce a report. Inferred formatting can change when a journal is
rewritten. There is no automatic archive of these inputs yet.

`query PRINT` exports the booked UTC day, original timestamp as
`executed_at`, persistent IDs and expanded transfer postings. Reloading
these entries does not generate another transfer. Keep the original journal
for editing pending instructions. Use `entry_meta('executed_at')` and
`entry_meta('event_id')` in posting queries.

Rust callers can inspect `Transaction::execution()` and use
`Transaction::set_execution` to set the UTC instant and identifiers
together. After a direct metadata edit, call `refresh_execution`.
Use `Directive::moment` and `Transfer::read` on source
entries, `rustledger_loader::process` for the canonical ledger, and
`process_for_report` for a read-only calendar projection. Never save a
report projection as the original book.

## Validating edits and saved journals

Use the Rust loader for text and for directives supplied by an editor or
database. The loader checks directive fields before booking and checks the
whole timeline, including generated receipts, before releasing a snapshot.
A typed date contains a calendar day. Send the original timestamp separately
in `executed_at`. Use the exact booking method on every account and keep
lot-selection metadata in its original type. Edit the source instruction
when changing flags on a split transfer.

Give each of the five account types a distinct root. You can swap names
in one journal. The loader checks the final configuration. An invalid
account mapping blocks financial results until you correct it. An account
can open once and close once. Duplicate declarations block queries and
reports. They cannot change earlier lot selection or extend the closing date.
A failed balance assertion (`E2001`) still allows diagnostic queries, but
blocks reports, including returns, budgets and period summaries.

To correct a purchase price through the typed API, keep the original
event ID and the inference markers. Rust checks the saved lot identity
and cost before it restores the original selector. It then recalculates
inferred amounts and verifies the exact balance. An edited settlement
stays explicit and must balance.

For a complete journal, retain both entries and options. In component 9.0,
pass both to `from-entries-with-options`. This reruns the declared checks.
`PRINT` and session formatting include the summary accounts and plugin
configuration. When a file and its host request the same check with the
same configuration, the check runs once. Native aliases count as the same
check. An explicit `python:` prefix selects a separate runtime. A finding from one check does
not suppress other checks on a usable journal. A proposed write blocks
financial results. A host still controls the files and plugin runtimes available
to the loader. An entries-only import has no way to recover those options.

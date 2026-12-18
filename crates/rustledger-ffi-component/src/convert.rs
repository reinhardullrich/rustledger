//! Conversion from `rustledger-core` types into the generated WIT types.
//!
//! The loader orchestration (`load_source`) is reused from `rustledger-ffi-wasi`,
//! but each core [`rustledger_core::Directive`] is mapped **directly** to its WIT
//! shape here (no JSON DTO middle layer). Mirrors the field mapping the former
//! JSON DTO conversion performed, emitting WIT types instead.
//!
//! Metadata retains its journal type, including accounts, currencies and dates.

use rustledger_core::{Directive, MetaValue, Metadata, NaiveDate};
use rustledger_ffi_wasi as ffi;
use rustledger_query::{Executor, IntervalUnit, Value, parse as parse_query};
use serde_json::Value as Json;

use crate::exports::rustledger::ledger::ledger as out;
use crate::rustledger::ledger::types as wit;

/// Core `Amount` → WIT `amount` (decimal preserved as text).
fn amount_from_core(a: &rustledger_core::Amount) -> wit::Amount {
    wit::Amount {
        number: a.number.to_string(),
        currency: a.currency.to_string(),
    }
}

/// Core `CostNumber` → WIT `cost-number` (mirrors the DTO's tagged mapping).
fn cost_number_from_core(n: rustledger_core::CostNumber) -> wit::CostNumber {
    match n {
        rustledger_core::CostNumber::PerUnit { value } => {
            wit::CostNumber::PerUnit(value.to_string())
        }
        rustledger_core::CostNumber::Total { value } => wit::CostNumber::Total(value.to_string()),
        rustledger_core::CostNumber::PerUnitFromTotal(b) => {
            wit::CostNumber::PerUnitFromTotal((b.per_unit.to_string(), b.total.to_string()))
        }
        rustledger_core::CostNumber::Compound { per_unit, total } => {
            wit::CostNumber::Compound((per_unit.to_string(), total.to_string()))
        }
    }
}

/// Core posting `CostSpec` → WIT `cost`. Every field optional (a bare `{USD}`
/// lot match carries no `number`), matching the lean `PostingCost` shape.
fn cost_from_core(c: &rustledger_core::CostSpec) -> wit::Cost {
    wit::Cost {
        merge: c.merge,
        number: c.number.clone().map(cost_number_from_core),
        currency: c.currency.as_ref().map(std::string::ToString::to_string),
        date: c.date.map(|d| d.to_string()),
        label: c.label.clone(),
    }
}

fn meta_value_from_core(v: &MetaValue) -> wit::MetaValue {
    match v {
        MetaValue::String(s) => wit::MetaValue::Text(s.clone()),
        MetaValue::Account(a) => wit::MetaValue::Account(a.to_string()),
        MetaValue::Currency(c) => wit::MetaValue::Currency(c.to_string()),
        MetaValue::Tag(t) => wit::MetaValue::Tag(t.to_string()),
        MetaValue::Link(l) => wit::MetaValue::Link(l.to_string()),
        MetaValue::Date(d) => wit::MetaValue::Date(d.to_string()),
        MetaValue::Number(n) => wit::MetaValue::Number(n.to_string()),
        MetaValue::Bool(b) => wit::MetaValue::Boolean(*b),
        MetaValue::Amount(a) => wit::MetaValue::Amount(amount_from_core(a)),
        MetaValue::None => wit::MetaValue::Null,
    }
}

/// Core metadata map → WIT `meta-entry` list, key-sorted (the source map has no
/// stable order; WIT has no map type so it is modeled as an ordered pair list).
fn meta_entries_from_core(m: &Metadata) -> Vec<(String, wit::MetaValue)> {
    let mut entries: Vec<(String, wit::MetaValue)> = m
        .iter()
        .map(|(k, v)| (k.to_string(), meta_value_from_core(v)))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries
}

/// Build the WIT `meta` record (source location + typed user key/values).
fn meta_from_core(m: &Metadata, line: u32, filename: &str, hash: String) -> wit::Meta {
    wit::Meta {
        filename: filename.to_string(),
        lineno: line,
        hash,
        user: meta_entries_from_core(m),
    }
}

/// Core `Posting` → WIT `posting` (mirrors `directive_to_json`'s posting arm:
/// units from the complete amount, optional cost/price, flag, posting meta).
fn posting_from_core(p: &rustledger_core::Posting) -> wit::Posting {
    wit::Posting {
        account: p.account.to_string(),
        units: p
            .units
            .as_ref()
            .and_then(|u| u.as_amount())
            .map(amount_from_core),
        cost: p.cost.as_deref().map(cost_from_core),
        price: p
            .price
            .as_ref()
            .and_then(|pr| pr.amount())
            .map(amount_from_core),
        flag: p.flag.map(|c| c.to_string()),
        meta: meta_entries_from_core(&p.wire_metadata()),
    }
}

/// Map a core [`Directive`] directly to its WIT shape, deriving `meta.hash` the
/// same way the DTO path did (`compute_directive_hash`). Field-for-field mirror
/// of the former JSON DTO conversion, emitting WIT types and fully-typed
/// metadata.
fn directive_from_core(d: &Directive, line: u32, filename: &str) -> wit::Directive {
    let hash = ffi::compute_directive_hash(d);
    let meta = |m: &Metadata| meta_from_core(m, line, filename, hash.clone());
    match d {
        Directive::Transaction(t) => wit::Directive::Transaction(wit::Transaction {
            date: t.date.to_string(),
            flag: t.flag.to_string(),
            payee: t.payee.as_ref().map(std::string::ToString::to_string),
            // Empty narration is omitted (the DTO maps "" → None).
            narration: if t.narration.is_empty() {
                None
            } else {
                Some(t.narration.to_string())
            },
            tags: t
                .tags()
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            links: t
                .links()
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            postings: t.postings.iter().map(|p| posting_from_core(p)).collect(),
            meta: meta(&t.meta),
        }),
        Directive::Open(o) => wit::Directive::Open(wit::OpenDir {
            date: o.date.to_string(),
            account: o.account.to_string(),
            currencies: o
                .currencies
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            booking: o.booking.as_deref().map(String::from),
            meta: meta(&o.meta),
        }),
        Directive::Close(c) => wit::Directive::Close(wit::CloseDir {
            date: c.date.to_string(),
            account: c.account.to_string(),
            meta: meta(&c.meta),
        }),
        Directive::Balance(b) => wit::Directive::Balance(wit::BalanceDir {
            date: b.date.to_string(),
            account: b.account.to_string(),
            amount: amount_from_core(&b.amount),
            tolerance: b.tolerance().map(|t| t.to_string()),
            // Filled in by `attach_balance_diffs` after validation runs (#1663);
            // `directive_from_core` has no ledger-wide context on its own.
            diff: None,
            meta: meta(&b.meta),
        }),
        Directive::Pad(p) => wit::Directive::Pad(wit::PadDir {
            date: p.date.to_string(),
            account: p.account.to_string(),
            source_account: p.source_account.to_string(),
            meta: meta(&p.meta),
        }),
        Directive::Commodity(c) => wit::Directive::Commodity(wit::CommodityDir {
            date: c.date.to_string(),
            currency: c.currency.to_string(),
            meta: meta(&c.meta),
        }),
        Directive::Price(p) => wit::Directive::Price(wit::PriceDir {
            date: p.date.to_string(),
            currency: p.currency.to_string(),
            amount: amount_from_core(&p.amount),
            meta: meta(&p.meta),
        }),
        Directive::Event(e) => wit::Directive::Event(wit::EventDir {
            date: e.date.to_string(),
            event_type: e.event_type.clone(),
            value: e.value.clone(),
            meta: meta(&e.meta),
        }),
        Directive::Note(n) => wit::Directive::Note(wit::NoteDir {
            date: n.date.to_string(),
            account: n.account.to_string(),
            comment: n.comment.clone(),
            tags: n
                .tags
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            links: n
                .links
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            meta: meta(&n.meta),
        }),
        Directive::Document(doc) => wit::Directive::Document(wit::DocumentDir {
            date: doc.date.to_string(),
            account: doc.account.to_string(),
            path: doc.path.clone(),
            tags: doc
                .tags
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            links: doc
                .links
                .iter()
                .map(std::string::ToString::to_string)
                .collect(),
            meta: meta(&doc.meta),
        }),
        Directive::Query(q) => wit::Directive::Query(wit::QueryDir {
            date: q.date.to_string(),
            name: q.name.clone(),
            query_string: q.query.clone(),
            meta: meta(&q.meta),
        }),
        Directive::Custom(c) => wit::Directive::Custom(wit::CustomDir {
            date: c.date.to_string(),
            custom_type: c.custom_type.clone(),
            // Carry the `value-type` tag (account/currency/tag/…) alongside the
            // value, which `meta-value` alone would flatten to `text`.
            values: c
                .values
                .iter()
                .map(|v| wit::TypedValue {
                    value_type: rustledger_core::meta_value_type_tag(v).to_string(),
                    value: meta_value_from_core(v),
                })
                .collect(),
            meta: meta(&c.meta),
        }),
    }
}

/// The name the loader gives source text (`ffi::helpers::load_source`), as
/// beancount's `load_string` names it, and so the file a source-text error
/// is in.
const SOURCE_NAME: &str = "<string>";

fn error(e: ffi::Error) -> wit::Error {
    wit::Error {
        message: e.message,
        code: e.code,
        filename: e.file,
        line: e.line,
        column: e.column,
        field: e.field,
        // DTO uses usize; WIT uses u32.
        entry_index: e.entry_index.map(|i| i as u32),
        severity: e.severity,
        phase: e.phase,
    }
}

/// Flatten a map into a key-sorted `list<tuple>` (WIT has no map type, so the
/// surface models maps as deterministically-ordered pair lists).
fn pairs<V>(m: std::collections::HashMap<String, V>) -> Vec<(String, V)> {
    let mut v: Vec<_> = m.into_iter().collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn options(o: ffi::LedgerOptions) -> wit::LedgerOptions {
    wit::LedgerOptions {
        title: o.title,
        operating_currency: o.operating_currency,
        name_assets: o.name_assets,
        name_liabilities: o.name_liabilities,
        name_equity: o.name_equity,
        name_income: o.name_income,
        name_expenses: o.name_expenses,
        documents: o.documents,
        commodities: o.commodities,
        booking_method: o.booking_method,
        display_precision: pairs(o.display_precision),
        declared_precision: pairs(o.declared_precision),
        raw_plugins: o.raw_plugins,
        checks: o.checks,
        render_commas: o.render_commas,
        account_rounding: o.account_rounding,
        account_previous_balances: o.account_previous_balances,
        account_previous_earnings: o.account_previous_earnings,
        account_previous_conversions: o.account_previous_conversions,
        account_current_earnings: o.account_current_earnings,
        account_current_conversions: o.account_current_conversions,
        account_unrealized_gains: o.account_unrealized_gains,
        conversion_currency: o.conversion_currency,
        use_total_cost_lot_matching: o.use_total_cost_lot_matching,
    }
}

/// `ledger.load` — parse + book `source`, returning a typed load result.
///
/// `expand_pads` materializes `pad` directives into synthesized `Padding`
/// transactions (balance consumers opt in); default-off is source-faithful (#1628).
pub fn load(source: &str, filename: &str, expand_pads: bool) -> out::LoadResult {
    load_result(ffi::helpers::load_source(source), filename, expand_pads)
}

/// Run the semantic validation session over a loaded result and return its
/// validation-phase errors. No load error stops it, as none stops the
/// validating loader `rledger check` runs: a parse error is reported and the
/// entries that did parse are validated, as `check` and bean-check validate
/// them. It used to return nothing on any parse-phase error, so one syntax
/// error hid every other finding (#2949).
///
/// Shared by `validate` and the `load`/`load_file` path so the primary load
/// surface reports balance-assertion failures (and the other Late checks) like
/// beancount's `loader.load_file` — not only `validate`. Embedders that load via
/// `load` (rustfava) would otherwise see a failing `balance` as `errors: []`
/// (#1663).
///
/// `filename` is the name the embedder gave the source, if any: a relative
/// `document` path resolves next to it, as beancount resolves it against the
/// filename handed to its parser. Without one there is nothing to resolve a
/// relative path against, so it is reported missing; the process's working
/// directory is never used (#2650).
fn semantic_validation_errors(
    loaded: &ffi::helpers::LoadResult,
    filename: Option<&str>,
) -> (Vec<ffi::Error>, Vec<rustledger_validate::BalanceActual>) {
    let today = jiff::ZonedDateTime::now().date();
    // The options `rledger check` validates with, from the ledger's own
    // (`LoadResult::validation_options`): a default set ignored
    // `tolerance_multiplier`, so a balance a pad left within the ledger's
    // tolerance was reported where `check` reports the pad unused (#2901).
    let mut validation_options = loaded.validation_options.clone();
    if let Some(dir) = filename
        .map(std::path::Path::new)
        .and_then(std::path::Path::parent)
        .filter(|d| !d.as_os_str().is_empty())
    {
        validation_options = validation_options.with_document_base(dir);
    }
    let session = rustledger_validate::ValidationSession::new(validation_options);
    // Early over the stream as written, Late (below) over the booked one, the
    // two streams the validating loader gives them: Early over the booked
    // stream saw elided amounts already filled in, so an E3002 on a
    // transaction booking still books was never reported here (#3001).
    let (mut session, mut verrs) = session.run_early_spanned(&loaded.pre_booking_directives, today);
    // A transaction booking refused is set aside as the validating loader
    // sets it aside (`Ledger::booking_refused`): Early saw it as written, Late
    // does not, and the session reports the account errors Early held for it.
    // Late over it counted its unbooked postings into the balances, so a
    // balance after a refused STRICT reduction reported a different
    // accumulated amount from `rledger check` and bean-check (#2937).
    let booked: std::borrow::Cow<'_, [rustledger_core::Spanned<Directive>]> =
        if loaded.booking_refused.is_empty() {
            std::borrow::Cow::Borrowed(&loaded.spanned_directives)
        } else {
            let mut booked = Vec::with_capacity(loaded.spanned_directives.len());
            for (index, directive) in loaded.spanned_directives.iter().enumerate() {
                if loaded.booking_refused.binary_search(&index).is_ok() {
                    session.note_refused_by_booking(directive);
                } else {
                    booked.push(directive.clone());
                }
            }
            std::borrow::Cow::Owned(booked)
        };
    let (session, late) = session.run_late_spanned(&booked, today);
    verrs.extend(late);
    // Capture the per-balance computed results (#1663) before `finalize` consumes
    // the session.
    let actuals = session.balance_actuals().to_vec();
    verrs.extend(session.finalize());
    // `load_source` already ran booking, which reports reduction failures
    // (insufficient units / no-matching-lot / ambiguous match) WITH transaction
    // context. The validation session re-derives the same failures context-free
    // (its reduce-check is a standalone-validation safety net), so a fresh error
    // here would duplicate the one already in `loaded.errors` — once with
    // context, once without (#1668). Drop a session error when a load error is
    // identical or is that message followed by booking's ` (date, "narration")`
    // suffix.
    let load_msgs: Vec<&str> = loaded.errors.iter().map(|e| e.message.as_str()).collect();
    let is_dup_of_booking = |msg: &str| {
        let with_ctx = format!("{msg} (");
        load_msgs
            .iter()
            .any(|lm| *lm == msg || lm.starts_with(&with_ctx))
    };
    let errors = verrs
        .into_iter()
        // Advisory-only diagnostics (E1004, closing an account with a
        // balance) are not reported, as `rledger check` and bean-check do not
        // report them; `rledger lint closed-nonempty` does (#2937).
        .filter(|err| !err.code.is_advisory_only())
        .filter(|err| !is_dup_of_booking(&err.message))
        .map(|err| {
            let mut e = ffi::Error::new(&err.message).validate_phase();
            // Preserve severity, like the loader path already does. Every
            // validation finding was crossing as `severity: "error"` because
            // that is `Error::new`'s default, so a WARNING flipped
            // `validate-result.valid` to false. Harmless while every validation
            // code was an error; E11001 is a warning that fires on ordinary
            // Fava-budgeted ledgers, so a host gating on `valid` would call a
            // perfectly loadable ledger broken over an extension-point
            // directive Fava itself ignores.
            if err.code.severity() == rustledger_validate::Severity::Warning {
                e.severity = "warning".to_string();
            }
            e.code = Some(err.code.code().to_string());
            // A span is a place in the source text (file id 0) only: one in a
            // plugin's directive (a placeholder id) or another file says
            // nothing about the text, and was mapped to whatever line of it
            // the offset fell on (#2935). The same file-id rule as the WASM
            // surface's `validation_error_to_wasm`
            // (`rustledger-wasm/src/helpers.rs`), which points back here;
            // change both together. The location itself is not a copy: both
            // read it from the loader's canonical, `SourceMap::locate`.
            if let Some(span) = err.span.filter(|_| err.file_id.is_none_or(|id| id == 0)) {
                // Line and column as the loader locates a finding, so as
                // `rledger check` reports them; the column was left out
                // (review of #2946, pinned by `check_parity`, whose BOM case
                // reads a column past 1).
                match loaded.source_map.locate(0, span.start()) {
                    Some(location) => {
                        e = e.with_line(location.line as u32);
                        e.column = Some(location.column as u32);
                    }
                    None => e = e.with_line(loaded.line_lookup.byte_to_line(span.start())),
                }
                e.file = Some(SOURCE_NAME.to_string());
            }
            e
        })
        .collect();
    (errors, actuals)
}

/// Attach the computed `diff` (`computed − asserted`) to each `balance`
/// directive entry from the validator's recorded results (#1663), keyed by
/// `(date, account, currency, asserted)`.
///
/// The asserted amount is part of the key because the other three do not
/// identify an assertion: a ledger may assert the same account and currency
/// twice on one date, with different amounts and so different differences.
/// Keying without it collapsed them, and one directive received the other's
/// diff (#2239; the query layer had the same bug, fixed in #2238).
///
/// The asserted number is compared as the STRING the WIT directive carries.
/// Both sides come from `Number::to_string()` on the same value --
/// `amount_from_core` for the directive, `BalanceActual::asserted` for the
/// validator's record -- so they agree by construction. Two assertions
/// matching on all four are the same assertion and share a difference, so
/// collapsing those is harmless.
///
/// Unlike `#balances.discrepancy`, this attaches a diff for EVERY assertion,
/// passing ones included, and the value is the RAW signed difference rather
/// than a pass/fail verdict. It is zero only on an exact match: an assertion
/// that passes *within tolerance* carries its real difference, e.g. `-0.01`
/// for `100.01` asserted against an accumulated `100.00` under a `0.05`
/// tolerance. That is this surface's contract (#1663) -- a consumer renders
/// per-assertion detail from it -- and it is why the query column, which
/// reports only failures, could not simply reuse this.
fn attach_balance_diffs(
    entries: &mut [wit::Directive],
    actuals: &[rustledger_validate::BalanceActual],
) {
    if actuals.is_empty() {
        return;
    }
    let map: std::collections::HashMap<(String, String, String, String), rustledger_core::Number> =
        actuals
            .iter()
            .map(|a| {
                (
                    (
                        a.date.to_string(),
                        a.account.to_string(),
                        a.currency.to_string(),
                        a.asserted.to_string(),
                    ),
                    a.diff.clone(),
                )
            })
            .collect();
    for entry in entries.iter_mut() {
        if let wit::Directive::Balance(b) = entry {
            let key = (
                b.date.clone(),
                b.account.clone(),
                b.amount.currency.clone(),
                b.amount.number.clone(),
            );
            if let Some(diff) = map.get(&key) {
                b.diff = Some(wit::Amount {
                    number: diff.to_string(),
                    currency: b.amount.currency.clone(),
                });
            }
        }
    }
}

/// Build a WIT load-result from a consumed `ffi-wasi` load result (shared by
/// `load` and `batch`). `batch` always passes `expand_pads = false` — its load
/// section is source-faithful and its queries pad-expand separately.
fn load_result(
    loaded: ffi::helpers::LoadResult,
    filename: &str,
    expand_pads: bool,
) -> out::LoadResult {
    // #1663: run semantic validation (balance assertions and the other Late
    // checks) so `load`/`load_file` report them like beancount's
    // `loader.load_file` — not only `validate`. Computed before `loaded` is
    // consumed below.
    let (validation_errs, balance_actuals) = semantic_validation_errors(&loaded, Some(filename));

    let blocked = loaded.blocks_queries()
        || validation_errs.iter().any(|e| {
            e.code
                .as_deref()
                .is_some_and(rustledger_loader::LedgerError::validation_blocks_queries)
        });
    // Synthesized pad transactions have no source line (tagged 0).
    let (directives, directive_lines) = if blocked {
        (vec![], vec![])
    } else if expand_pads {
        ffi::helpers::expand_pads(
            loaded.directives,
            loaded.directive_lines,
            &0u32,
            loaded.padding,
        )
    } else {
        (loaded.directives, loaded.directive_lines)
    };
    let mut entries: Vec<wit::Directive> = directives
        .iter()
        .zip(directive_lines.iter())
        .map(|(d, &line)| directive_from_core(d, line, filename))
        .collect();
    // #1663 (Part 2): stamp each `balance` directive with `computed − asserted`.
    attach_balance_diffs(&mut entries, &balance_actuals);
    let mut errors = errors_beside_validation(loaded.errors, &loaded.error_restates_e3002);
    errors.extend(validation_errs);
    // Last, once validation has run: in `errors` an option diagnostic is a
    // parse-phase error, which would have skipped it (#2929).
    errors.extend(loaded.option_errors);
    // The source is the loader's `<string>`; its errors are in the file the
    // embedder named, as its entries are.
    for e in &mut errors {
        if e.file.as_deref() == Some(SOURCE_NAME) {
            e.file = Some(filename.to_string());
        }
    }
    out::LoadResult {
        entries,
        errors: errors.into_iter().map(error).collect(),
        options: options(loaded.options),
        plugins: loaded
            .plugins
            .into_iter()
            .map(|p| wit::Plugin {
                name: p.name,
                config: p.config,
            })
            .collect(),
        includes: loaded
            .includes
            .into_iter()
            .map(|i| wit::SourceInclude {
                path: i.path,
                lineno: i.lineno,
            })
            .collect(),
    }
}

// ---- query + validate ----

fn realized_cost(c: &rustledger_core::Cost) -> wit::Cost {
    // A booked position carries a concrete per-unit cost (mirrors #1399).
    wit::Cost {
        merge: false,
        number: Some(wit::CostNumber::PerUnit(c.number.to_string())),
        currency: Some(c.currency.to_string()),
        date: c.date.map(|d| d.to_string()),
        label: c.label.clone(),
    }
}

fn position(p: &rustledger_core::Position) -> wit::Position {
    wit::Position {
        units: wit::Amount {
            number: p.units.number.to_string(),
            currency: p.units.currency.to_string(),
        },
        cost: p.cost.as_ref().map(realized_cost),
    }
}

/// `rustledger_query::Value` → WIT `query-value` (mirrors `value_to_json`,
/// but typed). `object`/`set` are self-referential — WIT can't type them, so
/// they fall to the `json` escape hatch via the reused `value_to_json`.
fn query_value(v: &Value) -> wit::QueryValue {
    use wit::QueryValue as Q;
    match v {
        Value::Null => Q::Null,
        Value::Boolean(b) => Q::Boolean(*b),
        Value::String(s) => Q::Text(s.clone()),
        Value::Date(d) => Q::Date(d.to_string()),
        Value::Number(n) => Q::Number(n.to_string()),
        Value::Amount(a) => Q::Amount(wit::Amount {
            number: a.number.to_string(),
            currency: a.currency.to_string(),
        }),
        Value::Position(p) => Q::Position(position(p)),
        // The positions the CLI prints for the same cell (#3261): same-key
        // lots netted, a lot sold down to zero dropped, in display order.
        Value::Inventory(inv) => Q::Inventory(
            rustledger_query::output_positions(inv)
                .iter()
                .map(|p| position(&p.to_position()))
                .collect(),
        ),
        Value::StringSet(set) => Q::StringSet(set.clone()),
        Value::Metadata(m) => Q::Metadata(
            // `Display`, matching the canonical CLI, not `Debug` (which leaked
            // the Rust wrapper, e.g. `String("foo")`).
            m.iter()
                .map(|(k, val)| (k.to_string(), format!("{val}")))
                .collect(),
        ),
        Value::Interval(iv) => Q::Interval(wit::Interval {
            count: iv.count,
            unit: match iv.unit {
                IntervalUnit::Day => wit::IntervalUnit::Day,
                IntervalUnit::Week => wit::IntervalUnit::Week,
                IntervalUnit::Month => wit::IntervalUnit::Month,
                IntervalUnit::Quarter => wit::IntervalUnit::Quarter,
                IntervalUnit::Year => wit::IntervalUnit::Year,
            },
        }),
        Value::Object(_) | Value::Set(_) => Q::Json(value_to_json(v).to_string()),
    }
}

/// `rustledger_query::Value` → `serde_json` form, for the `object`/`set` cases
/// that WIT can't type (they are self-referential). Self-contained equivalent of
/// the former JSON DTO query-value conversion — recursion has to handle every
/// nested variant even though only `object`/`set` reach it here.
fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Boolean(b) => Json::Bool(*b),
        Value::String(s) => Json::String(s.clone()),
        Value::Date(d) => Json::String(d.to_string()),
        Value::Number(d) => serde_json::json!({ "number": d.to_string() }),
        Value::Amount(a) => serde_json::json!({
            "number": a.number.to_string(),
            "currency": a.currency.to_string(),
        }),
        Value::Position(p) => position_to_json(p),
        Value::Inventory(inv) => {
            let positions: Vec<Json> = rustledger_query::output_positions(inv)
                .iter()
                .map(|p| position_to_json(&p.to_position()))
                .collect();
            serde_json::json!({ "positions": positions })
        }
        Value::StringSet(set) => serde_json::json!(set),
        Value::Object(obj) => {
            let mut map = serde_json::Map::new();
            for (k, v) in obj.as_ref() {
                map.insert(k.clone(), value_to_json(v));
            }
            Json::Object(map)
        }
        Value::Metadata(m) => {
            let obj: serde_json::Map<String, Json> = m
                .iter()
                .map(|(k, v)| (k.to_string(), rustledger_core::meta_value_to_json(v)))
                .collect();
            Json::Object(obj)
        }
        Value::Interval(iv) => serde_json::json!({
            "count": iv.count,
            "unit": match iv.unit {
                IntervalUnit::Day => "day",
                IntervalUnit::Week => "week",
                IntervalUnit::Month => "month",
                IntervalUnit::Quarter => "quarter",
                IntervalUnit::Year => "year",
            },
        }),
        Value::Set(set) => Json::Array(set.iter().map(value_to_json).collect()),
    }
}

/// A position's units (+ realized per-unit cost, when held at cost) as JSON.
/// Mirrors the former JSON DTO position conversion.
fn position_to_json(p: &rustledger_core::Position) -> Json {
    let mut obj = serde_json::json!({
        "units": {
            "number": p.units.number.to_string(),
            "currency": p.units.currency.to_string(),
        }
    });
    if let Some(cost) = &p.cost {
        let mut cost_obj = serde_json::json!({
            "number": { "kind": "per_unit", "value": cost.number.to_string() },
            "currency": cost.currency.to_string(),
        });
        if let Some(date) = cost.date {
            cost_obj["date"] = Json::String(date.to_string());
        }
        if let Some(label) = &cost.label {
            cost_obj["label"] = Json::String(label.clone());
        }
        obj["cost"] = cost_obj;
    }
    obj
}

/// Datatype string for a query `Value` (column-type inference). Self-contained
/// equivalent of the former JSON DTO datatype helper.
const fn value_datatype(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Boolean(_) => "bool",
        Value::String(_) => "str",
        Value::Date(_) => "date",
        Value::Number(_) => "Number",
        Value::Amount(_) => "Amount",
        Value::Position(_) => "Position",
        Value::Inventory(_) => "Inventory",
        Value::StringSet(_) | Value::Set(_) => "set",
        Value::Object(_) => "object",
        Value::Metadata(_) => "Metadata",
        Value::Interval(_) => "Interval",
    }
}

fn simple_error(message: String) -> wit::Error {
    error(ffi::Error::new(message))
}

/// `ledger.validate` — parse + semantic validation. Mirrors the JSON-RPC
/// `handle_validate` orchestration (`load_source` + `ValidationSession`).
pub fn validate(source: &str) -> out::ValidateResult {
    let load = ffi::helpers::load_source(source);
    let (validation_errs, _actuals) = semantic_validation_errors(&load, None);
    let mut errors = errors_beside_validation(load.errors, &load.error_restates_e3002);
    errors.extend(validation_errs);
    validate_result(errors, load.option_errors)
}

/// The errors of a load that did not validate, as a surface that validates it
/// itself reports them: all but the booking failures that restate an E3002
/// its validation reports (#2998), so one cause is one error, as in
/// `rledger check`. `restates` is parallel to `errors`
/// ([`ffi::helpers::LoadResult::error_restates_e3002`]).
fn errors_beside_validation(errors: Vec<ffi::Error>, restates: &[bool]) -> Vec<ffi::Error> {
    errors
        .into_iter()
        .zip(restates.iter().copied().chain(std::iter::repeat(false)))
        .filter(|&(_, restated)| !restated)
        .map(|(error, _)| error)
        .collect()
}

/// The validate-result for a load's `errors` (its own and its validation
/// findings) and its option diagnostics, shared by `validate` and
/// `validate-file` so the two count alike.
///
/// The option diagnostics go last and are counted in neither count: they are
/// parse-phase on the wire, and `parse-error-count` counts the source's parse
/// errors (#2929). `valid` goes by severity: it was `errors.is_empty()`, so a
/// warning alone (an E7003 duplicate option, a plugin's notice) made a ledger
/// invalid that `rledger check` passes.
fn validate_result(
    mut errors: Vec<ffi::Error>,
    option_errors: Vec<ffi::Error>,
) -> out::ValidateResult {
    let parse_error_count = errors.iter().filter(|e| e.phase == "parse").count();
    let validate_error_count = errors.iter().filter(|e| e.phase == "validate").count();
    errors.extend(option_errors);
    out::ValidateResult {
        valid: !errors.iter().any(ffi::Error::is_error),
        errors: errors.into_iter().map(error).collect(),
        parse_error_count: parse_error_count as u32,
        validate_error_count: validate_error_count as u32,
    }
}

/// `query.execute` — run a BQL query against `source`.
pub fn query(source: &str, query_str: &str) -> out::QueryResult {
    query_loaded(&ffi::helpers::load_query_source(source), query_str)
}

/// The ledger's effective booking method from the loaded options, the
/// default BQL realizes with (#2386).
///
/// `booking_method` is the options' `booking-method`, the loader's option value, `"STRICT"` unless the file
/// set it, and every FFI load books with the STRICT `LoadOptions` default, so
/// parsing it gives the loader's `Ledger::booking_method`. An unparsable
/// value falls back to STRICT, as the loader does.
/// The accounts `FROM ... OPEN ON / CLOSE / CLEAR` summarize into (#2401,
/// #2406), resolved from the options' leaf names (#2408).
fn summary_accounts_from(o: &SummaryOptions<'_>) -> rustledger_query::executor::SummaryAccounts {
    rustledger_query::executor::SummaryAccounts {
        // The options carry LEAF names under `name_equity`, as beancount's
        // options map does (#2408); resolve them the one way the loader does.
        previous_balances: rustledger_loader::resolve_leaf_account(
            o.name_equity,
            o.previous_balances,
        ),
        previous_earnings: rustledger_loader::resolve_leaf_account(
            o.name_equity,
            o.previous_earnings,
        ),
        previous_conversions: rustledger_loader::resolve_leaf_account(
            o.name_equity,
            o.previous_conversions,
        ),
        current_earnings: rustledger_loader::resolve_leaf_account(
            o.name_equity,
            o.current_earnings,
        ),
        // Unset (a host's own options may omit it), beancount's default leaf,
        // as the loader's `Options::current_conversions_account` resolves it.
        current_conversions: rustledger_loader::resolve_leaf_account(
            o.name_equity,
            o.current_conversions
                .unwrap_or(rustledger_loader::DEFAULT_CURRENT_CONVERSIONS),
        ),
        conversion_currency: o.conversion_currency.unwrap_or("NOTHING").to_owned(),
    }
}

/// The option fields [`summary_accounts_from`] reads, borrowed from either the
/// wasi-side `LedgerOptions` or the WIT one, which carry the same names.
struct SummaryOptions<'o> {
    name_equity: &'o str,
    previous_balances: &'o str,
    previous_earnings: &'o str,
    previous_conversions: &'o str,
    current_earnings: &'o str,
    current_conversions: Option<&'o str>,
    conversion_currency: Option<&'o str>,
}

/// Borrow the summary-account fields of an options value; both
/// `LedgerOptions` types spell them identically.
macro_rules! summary_options {
    ($o:expr) => {
        SummaryOptions {
            name_equity: &$o.name_equity,
            previous_balances: &$o.account_previous_balances,
            previous_earnings: &$o.account_previous_earnings,
            previous_conversions: &$o.account_previous_conversions,
            current_earnings: &$o.account_current_earnings,
            current_conversions: $o.account_current_conversions.as_deref(),
            conversion_currency: $o.conversion_currency.as_deref(),
        }
    };
}

// Both wire representations carry the same journal fields. Keep the
// default-elision policy in the loader alongside the native exporter.
macro_rules! journal_settings {
    ($o:expr) => {{
        let mut opts = rustledger_loader::Options::default();
        opts.title.clone_from(&$o.title);
        opts.documents.clone_from(&$o.documents);
        opts.account_previous_balances
            .clone_from(&$o.account_previous_balances);
        opts.account_previous_earnings
            .clone_from(&$o.account_previous_earnings);
        opts.account_previous_conversions
            .clone_from(&$o.account_previous_conversions);
        opts.account_current_earnings
            .clone_from(&$o.account_current_earnings);
        opts.account_current_conversions
            .clone_from(&$o.account_current_conversions);
        opts.account_unrealized_gains
            .clone_from(&$o.account_unrealized_gains);
        opts.account_rounding.clone_from(&$o.account_rounding);
        opts.conversion_currency.clone_from(&$o.conversion_currency);
        opts.journal_settings()
    }};
}

/// Refuse when a load error blocks queries, then run one query over the
/// pad-expanded directives (FFI's `load_source` does not pad-expand, so
/// balance-computing consumers must opt in explicitly).
///
/// The rule is the file-based surfaces' (#2861, #2882): a parse error or a
/// booking failure refuses, reporting the load's errors; any other load error,
/// a plugin's among them, is reported ahead of the rows. Before #2882 any load
/// error refused, a plugin's warning included.
fn query_loaded(loaded: &ffi::helpers::LoadResult, query_str: &str) -> out::QueryResult {
    if loaded.blocks_queries() {
        return out::QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
            errors: load_errors(loaded),
        };
    }
    let directives = rustledger_booking::merge_with_padding_spanned(
        &loaded.spanned_directives,
        loaded.padding.clone(),
    );
    let memo = std::sync::OnceLock::new();
    with_load_errors(
        loaded,
        run_query(
            &directives,
            &loaded.source_map,
            loaded_query_context(loaded, &memo),
            query_str,
        ),
    )
}

/// The errors a query over `loaded` lists: the load's errors, then its option
/// diagnostics as a query lists them (#2929): a rejected `booking_method`'s
/// E7002 is the refusal that says why the query does not answer (#2911,
/// [`rustledger_loader::Ledger::query_option_errors`]).
fn load_errors(loaded: &ffi::helpers::LoadResult) -> Vec<wit::Error> {
    loaded
        .errors
        .iter()
        .chain(&loaded.query_option_errors)
        .cloned()
        .map(error)
        .collect()
}

/// `result` with `loaded`'s errors (none of which blocks queries) ahead of
/// the query's own, as a session's `query` reports them.
fn with_load_errors(
    loaded: &ffi::helpers::LoadResult,
    mut result: out::QueryResult,
) -> out::QueryResult {
    result.errors.splice(0..0, load_errors(loaded));
    result
}

/// The context of a query over a source loaded with
/// [`ffi::helpers::load_source`]: the options' classification, and
/// `#balances.discrepancy` recomputed from the source only when a query reads
/// it (#2823), so an ordinary query costs nothing extra and the load stays
/// load-only.
fn loaded_query_context<'a>(
    loaded: &'a ffi::helpers::LoadResult,
    memo: &'a std::sync::OnceLock<Vec<rustledger_loader::BalanceDiscrepancy>>,
) -> rustledger_query::executor::LedgerContext<'a> {
    rustledger_query::executor::LedgerContext {
        account_types: account_types_from(&loaded.options),
        booking_method: booking_method_from(&loaded.options.booking_method),
        summary_accounts: summary_accounts_from(&summary_options!(loaded.options)),
        journal: rustledger_query::executor::JournalOptions {
            use_total_cost_lot_matching: loaded.options.use_total_cost_lot_matching,
            display_precision: loaded
                .options
                .declared_precision
                .clone()
                .into_iter()
                .collect(),
            operating_currency: loaded.options.operating_currency.clone(),
            render_commas: loaded.options.render_commas,
            raw_plugins: loaded.options.raw_plugins.clone(),
            checks: loaded.options.checks.clone(),
            settings: journal_settings!(loaded.options),
        },
        balance_discrepancies: rustledger_query::executor::BalanceDiscrepancies::recomputed_from(
            &loaded.source_map,
            rustledger_loader::LoadOptions::default(),
            memo,
        ),
    }
}

/// Run one query against already-loaded, pad-expanded directives.
/// Build the config-aware account-type classifier from loaded ledger
/// options, so BQL `POSSIGN`/`ACCOUNT_SORTKEY` honor `name_*` renames the
/// way beanquery does (L5).
fn account_types_from(
    options: &rustledger_ffi_wasi::LedgerOptions,
) -> rustledger_core::AccountTypes {
    rustledger_core::AccountTypes {
        assets: options.name_assets.clone(),
        liabilities: options.name_liabilities.clone(),
        equity: options.name_equity.clone(),
        income: options.name_income.clone(),
        expenses: options.name_expenses.clone(),
    }
}

/// The ledger-wide booking method for the held options' `booking-method`,
/// resolved by the loader's one rule, [`rustledger_loader::Options::effective_booking_method`],
/// over the loader's default, rather than parsed here (#2911): the value is
/// read back through `Options::set`, so it is validated as the loader
/// validates the option.
fn booking_method_from(booking_method: &str) -> rustledger_core::BookingMethod {
    let mut options = rustledger_loader::Options::new();
    options.set("booking_method", booking_method);
    options.effective_booking_method(rustledger_loader::LoadOptions::default().booking_method)
}

/// Run one query over pad-expanded, spanned `directives` (their source
/// columns resolve from `source_map`, #2825) with the ledger's `context`,
/// through [`Executor::for_ledger`], the constructor the CLI and the WASM
/// API use too.
pub fn run_query(
    directives: &[rustledger_core::Spanned<rustledger_core::Directive>],
    source_map: &rustledger_loader::SourceMap,
    context: rustledger_query::executor::LedgerContext<'_>,
    query_str: &str,
) -> out::QueryResult {
    run_query_with_tables(directives, source_map, context, query_str, None)
}

/// [`run_query`], with the tables earlier `CREATE TABLE`s made: the query
/// sees them, and leaves behind any it creates (#2579). A `session` passes
/// its own, so a table one `query` call makes is there for the next.
fn run_query_with_tables(
    directives: &[rustledger_core::Spanned<rustledger_core::Directive>],
    source_map: &rustledger_loader::SourceMap,
    context: rustledger_query::executor::LedgerContext<'_>,
    query_str: &str,
    tables: Option<&std::cell::RefCell<rustledger_query::executor::CreatedTables>>,
) -> out::QueryResult {
    let parsed = match parse_query(query_str) {
        Ok(q) => q,
        Err(e) => {
            return out::QueryResult {
                columns: vec![],
                rows: vec![],
                errors: vec![simple_error(e.to_string())],
            };
        }
    };
    let mut executor = Executor::for_ledger(directives, source_map, context);
    if let Some(tables) = tables {
        executor.set_created_tables(tables.take());
    }
    let executed = executor.execute(&parsed);
    // Back to the session whatever the query did: a failed query leaves
    // the tables as they were.
    if let Some(tables) = tables {
        tables.replace(executor.take_created_tables());
    }
    match executed {
        Ok(result) => {
            // Infer each column's datatype from its first NON-NULL value.
            // First-row-only inference declared "null" for columns whose
            // first row happened to be NULL, and baked in whichever shape row
            // one carried for expressions that were type-unstable across rows
            // (#1701) — the host trusts this declaration when deserializing
            // every row.
            let columns = if result.rows.is_empty() {
                result
                    .columns
                    .iter()
                    .map(|name| wit::ColumnInfo {
                        name: name.clone(),
                        datatype: "str".to_string(),
                    })
                    .collect()
            } else {
                result
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        let datatype = result
                            .rows
                            .iter()
                            .map(|row| &row[i])
                            .find(|v| !matches!(v, Value::Null))
                            .map_or("null", value_datatype);
                        wit::ColumnInfo {
                            name: name.clone(),
                            datatype: datatype.to_string(),
                        }
                    })
                    .collect()
            };
            let rows = result
                .rows
                .iter()
                .map(|row| row.iter().map(query_value).collect())
                .collect();
            out::QueryResult {
                columns,
                rows,
                errors: vec![],
            }
        }
        Err(e) => out::QueryResult {
            columns: vec![],
            rows: vec![],
            errors: vec![simple_error(format!("Query error: {e}"))],
        },
    }
}

/// The error every query of a refused [`batch`] reports first. When a load
/// error caused the refusal, it is in the batch's `load`. When a rejected
/// `booking_method` whose booking differs from the request caused it (#2911),
/// the batch's `load` lists that option's plain E7002 among its option
/// diagnostics (#2929), and the refusal, which says why no query answers,
/// follows this error in each query's own errors.
const BATCH_REFUSED: &str =
    "Cannot execute query: the ledger failed financial checks. See the load diagnostics.";

/// Book once and apply the same refusal rule to every query in the batch.
pub fn batch(source: &str, queries: &[String]) -> out::BatchResult {
    let loaded = ffi::helpers::load_query_source(source);
    let query_results: Vec<out::QueryResult> = if loaded.blocks_queries() {
        queries
            .iter()
            .map(|_| out::QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
                // The refusal names itself; the cause is in the load, or,
                // for a rejected `booking_method`, follows it here (#2911):
                // the load lists only that option's plain E7002.
                errors: std::iter::once(simple_error(BATCH_REFUSED.to_string()))
                    .chain(loaded.query_refusal.iter().cloned().map(error))
                    .collect(),
            })
            .collect()
    } else {
        let directives = rustledger_booking::merge_with_padding_spanned(
            &loaded.spanned_directives,
            loaded.padding.clone(),
        );
        // One memo for the batch: discrepancies are recomputed at most once,
        // by the first query that reads them (#2823).
        let memo = std::sync::OnceLock::new();
        queries
            .iter()
            .map(|q| {
                with_load_errors(
                    &loaded,
                    run_query(
                        &directives,
                        &loaded.source_map,
                        loaded_query_context(&loaded, &memo),
                        q,
                    ),
                )
            })
            .collect()
    };
    // One name for the source across the batch: its entries and load errors
    // are `<stdin>`, so its query errors are too, not the loader's `<string>`.
    let queries = query_results
        .into_iter()
        .map(|mut r| {
            r.errors = named_source(r.errors, STDIN_NAME);
            r
        })
        .collect();
    out::BatchResult {
        load: load_result(loaded, STDIN_NAME, false),
        queries,
    }
}

/// The name a source-text surface with no name from the embedder gives its
/// entries (`batch`, a session from source).
const STDIN_NAME: &str = "<stdin>";

/// `errors` with the loader's name for the source text ([`SOURCE_NAME`])
/// replaced by `name`, the one the surface gives its entries, so an error
/// and the entry it is about name one file.
fn named_source(errors: Vec<wit::Error>, name: &str) -> Vec<wit::Error> {
    errors
        .into_iter()
        .map(|mut e| {
            if e.filename.as_deref() == Some(SOURCE_NAME) {
                e.filename = Some(name.to_string());
            }
            e
        })
        .collect()
}

// ---- file variants ----

fn read_file(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("Failed to read file '{path}': {e}"))
}

/// `ledger.loadFile` — load from a path, resolving `include` directives, with
/// a post-booking plugin pass.
///
/// Includes are confined to the entry file's directory tree by default;
/// `allow_unrestricted_includes == true` lifts that path-traversal protection
/// (so the safe state is the `false`/zero default). The flag is negated into
/// the loader's `path_security` at the boundary.
/// A filesystem that reads from the WASI-preopened disk but delegates GPG
/// decryption to the **host** via the `host.decrypt` import.
///
/// A WASI guest can neither spawn `gpg` nor reach the user's keyring, so
/// `.gpg`/`.asc` inputs can't be decrypted in the sandbox. The embedder (which
/// runs natively and holds that authority) satisfies the import — the
/// capability-passing pattern the WASI/component model is built around (#1667).
#[derive(Debug)]
struct HostDecryptFs(rustledger_loader::DiskFileSystem);

impl rustledger_loader::FileSystem for HostDecryptFs {
    fn read(
        &self,
        path: &std::path::Path,
    ) -> Result<rustledger_loader::SourceText, rustledger_loader::LoadError> {
        self.0.read(path)
    }

    fn exists(&self, path: &std::path::Path) -> bool {
        self.0.exists(path)
    }

    fn dir_exists(&self, path: &std::path::Path) -> bool {
        self.0.dir_exists(path)
    }

    fn is_encrypted(&self, path: &std::path::Path) -> bool {
        self.0.is_encrypted(path)
    }

    fn normalize(&self, path: &std::path::Path) -> std::path::PathBuf {
        self.0.normalize(path)
    }

    fn normalize_lexical(&self, path: &std::path::Path) -> std::path::PathBuf {
        self.0.normalize_lexical(path)
    }

    fn supports_parallel_read(&self) -> bool {
        self.0.supports_parallel_read()
    }

    fn glob(&self, pattern: &str) -> Result<Vec<std::path::PathBuf>, String> {
        self.0.glob(pattern)
    }

    fn decrypt(
        &self,
        path: &std::path::Path,
    ) -> Result<rustledger_loader::SourceText, rustledger_loader::LoadError> {
        // Read the ciphertext from the sandbox, then hand it to the host to
        // decrypt with its keyring (the guest cannot) — #1667.
        let ciphertext =
            std::fs::read(path).map_err(|e| rustledger_loader::LoadError::Decryption {
                path: path.to_path_buf(),
                message: format!("failed to read encrypted file: {e}"),
            })?;
        let plaintext =
            crate::rustledger::ledger::host::decrypt(&ciphertext).map_err(|message| {
                rustledger_loader::LoadError::Decryption {
                    path: path.to_path_buf(),
                    message,
                }
            })?;
        Ok(plaintext.into())
    }
}

// Build the run list and the exported configuration together. A diagnostic
// from a journal check need not prevent another check from inspecting the book.
fn run_file_checks(
    mut fl: ffi::helpers::FileLoad,
    host: &[String],
) -> (ffi::helpers::FileLoad, Vec<String>, bool) {
    let opts = &mut fl.options;
    let mut extra = Vec::new();
    for name in host {
        if fl.plugins.iter().any(|p| {
            rustledger_loader::CheckIdentity::new(&p.name, p.config.as_deref())
                == rustledger_loader::CheckIdentity::new(name, None)
        }) {
            continue;
        }
        extra.push(name.clone());
        fl.plugins.push(ffi::Plugin {
            name: name.clone(),
            config: None,
        });
        if let Some(raw) = &mut opts.raw_plugins
            && rustledger_core::BuiltinPlugin::from_module(name).is_some()
        {
            raw.push(name.clone());
        } else {
            opts.checks.push((name.clone(), None));
        }
    }
    let mut blocked = fl.error_blocks_queries.iter().any(|&b| b);
    if !blocked && !extra.is_empty() {
        let names = extra.iter().map(String::as_str).collect::<Vec<_>>();
        let mut findings = Vec::new();
        (fl.directives, fl.directive_lines, fl.directive_files) = ffi::helpers::apply_plugins(
            &names,
            fl.directives,
            fl.directive_lines,
            fl.directive_files,
            &mut findings,
            opts,
            &fl.source_map,
        );
        blocked = findings
            .iter()
            .any(|e| e.code.as_deref() == Some("PLUGIN_WRITE"));
        fl.errors.extend(findings);
    }
    blocked |= fl.query_refusal.is_some();
    (fl, extra, blocked)
}

pub fn load_file(
    path: &str,
    allow_unrestricted_includes: bool,
    plugins: &[String],
    expand_pads: bool,
) -> out::LoadResult {
    // The loader takes `path_security` (true = confine includes); the WIT flag
    // is inverted so the safe state is the `false`/zero default.
    let path_security = !allow_unrestricted_includes;
    // Inject a filesystem that routes GPG decryption to the `host.decrypt`
    // import — the sandbox can't run gpg or read the keyring (#1667).
    let fs = Box::new(HostDecryptFs(rustledger_loader::DiskFileSystem));
    // Validated as `rledger check` validates it, the findings at their own
    // file and line: `load-file` reported none at all (#2935).
    match ffi::helpers::load_file_with_fs(std::path::Path::new(path), path_security, Some(fs), true)
    {
        Ok(fl) => {
            let (fl, _, blocked) = run_file_checks(fl, plugins);
            let mut errors = fl.errors;
            let (opts, plugin_dtos) = (fl.options, fl.plugins);
            let padding = fl.padding;
            let loaded_files = fl.loaded_files;
            let (directives, directive_lines, directive_files) =
                (fl.directives, fl.directive_lines, fl.directive_files);
            errors.extend(fl.validation_errors);
            errors.extend(fl.option_errors);
            // Opt-in pad expansion for balance consumers (#1628); synthesized
            // transactions have no source location.
            let (directives, directive_lines, directive_files) = if blocked {
                (vec![], vec![], vec![])
            } else if expand_pads {
                let tags: Vec<(u32, String)> =
                    directive_lines.into_iter().zip(directive_files).collect();
                let (directives, tags) = ffi::helpers::expand_pads(
                    directives,
                    tags,
                    &(0u32, "<synthesized>".to_string()),
                    padding,
                );
                let (lines, files): (Vec<u32>, Vec<String>) = tags.into_iter().unzip();
                (directives, lines, files)
            } else {
                (directives, directive_lines, directive_files)
            };
            let entries = directives
                .iter()
                .enumerate()
                .map(|(i, d)| {
                    let line = directive_lines.get(i).copied().unwrap_or(0);
                    let file = directive_files.get(i).map_or("<unknown>", String::as_str);
                    directive_from_core(d, line, file)
                })
                .collect();
            out::LoadResult {
                entries,
                errors: errors.into_iter().map(error).collect(),
                options: options(opts),
                plugins: plugin_dtos
                    .into_iter()
                    .map(|p| wit::Plugin {
                        name: p.name,
                        config: p.config,
                    })
                    .collect(),
                // File load reports the resolved file set (no per-include line),
                // carried in `includes` with lineno 0.
                includes: loaded_files
                    .into_iter()
                    .map(|p| wit::SourceInclude { path: p, lineno: 0 })
                    .collect(),
            }
        }
        Err(e) => out::LoadResult {
            entries: vec![],
            errors: vec![simple_error(e)],
            options: options(ffi::LedgerOptions::default()),
            plugins: vec![],
            includes: vec![],
        },
    }
}

/// Validate the ledger at `path` as `rledger check` does.
///
/// It is loaded as a file, its includes resolved (confined to the ledger's
/// tree, as `load-file` and `query-file` confine them by default), and
/// validated by the canonical pipeline, so every finding is reported at its
/// own file and line (#2935). It used to read the text and validate it as one
/// source, with no include resolution, so a ledger split across files was
/// validated without most of its directives. A load failure becomes an
/// invalid result carrying it.
pub fn validate_file(path: &str) -> out::ValidateResult {
    let fs = Box::new(HostDecryptFs(rustledger_loader::DiskFileSystem));
    match ffi::helpers::load_file_with_fs(std::path::Path::new(path), true, Some(fs), true) {
        Ok(fl) => {
            let mut errors = fl.errors;
            errors.extend(fl.validation_errors);
            validate_result(errors, fl.option_errors)
        }
        Err(e) => out::ValidateResult {
            valid: false,
            errors: vec![simple_error(e)],
            parse_error_count: 0,
            validate_error_count: 0,
        },
    }
}

/// Run a single BQL query against the ledger at `path`.
///
/// It is loaded as a file, as a `SessionState::from_file` with no extra
/// plugins loads it: its includes resolve (confined to the ledger's tree, as
/// `load-file` confines them by default) and the source columns name the real
/// files, as bean-query's do (#2825). It used to read the text and query it
/// as an unnamed source, with no include resolution. A load failure becomes an
/// errored result.
pub fn query_file(path: &str, query_str: &str) -> out::QueryResult {
    SessionState::from_file(path, false, &[]).query(query_str)
}

/// Run several BQL queries against the ledger at `path`, loading it once as
/// a file, as [`query_file`] does (#2825). The discrepancies a query reads
/// are computed once for the batch.
pub fn batch_file(path: &str, queries: &[String]) -> out::BatchResult {
    let session = SessionState::from_file(path, false, &[]);
    let queries = queries.iter().map(|q| session.query(q)).collect();
    out::BatchResult {
        load: session.info(),
        queries,
    }
}

// ---- builder: WIT input -> core directive (reverse of the output path) ----

fn json_from_meta_value(v: &wit::MetaValue) -> Json {
    match v {
        wit::MetaValue::Text(s) => Json::String(s.clone()),
        wit::MetaValue::Date(s) => serde_json::json!({"date": s}),
        wit::MetaValue::Link(s) => serde_json::json!({"link": s}),
        wit::MetaValue::Tag(s) => serde_json::json!({"tag": s}),
        wit::MetaValue::Currency(s) => serde_json::json!({"currency": s}),
        wit::MetaValue::Account(s) => serde_json::json!({"account": s}),
        // Preserve the numeric tag even for fractions, which are not JSON literals.
        wit::MetaValue::Number(s) => serde_json::json!({"number": s}),
        wit::MetaValue::Boolean(b) => Json::Bool(*b),
        wit::MetaValue::Amount(a) => {
            serde_json::json!({"number": a.number, "currency": a.currency})
        }
        wit::MetaValue::Null => Json::Null,
    }
}

fn input_meta(entries: &[(String, wit::MetaValue)]) -> std::collections::HashMap<String, Json> {
    entries
        .iter()
        .map(|(k, v)| (k.clone(), json_from_meta_value(v)))
        .collect()
}

fn input_amount(a: &wit::Amount) -> ffi::InputAmount {
    ffi::InputAmount {
        number: a.number.clone(),
        currency: a.currency.clone(),
    }
}

fn input_cost_number(n: &wit::CostNumber) -> ffi::InputCostNumber {
    match n {
        wit::CostNumber::PerUnit(v) => ffi::InputCostNumber::PerUnit { value: v.clone() },
        wit::CostNumber::Total(v) => ffi::InputCostNumber::Total { value: v.clone() },
        wit::CostNumber::PerUnitFromTotal((per_unit, total)) => {
            ffi::InputCostNumber::PerUnitFromTotal {
                per_unit: per_unit.clone(),
                total: total.clone(),
            }
        }
        wit::CostNumber::Compound((per_unit, total)) => ffi::InputCostNumber::Compound {
            per_unit: per_unit.clone(),
            total: total.clone(),
        },
    }
}

fn input_cost(c: &wit::InputCost) -> ffi::InputCost {
    ffi::InputCost {
        number: c.number.as_ref().map(input_cost_number),
        currency: c.currency.clone(),
        date: c.date.clone(),
        label: c.label.clone(),
        merge: c.merge,
    }
}

fn input_posting(p: &wit::InputPosting) -> ffi::InputPosting {
    ffi::InputPosting {
        flag: None,
        account: p.account.clone(),
        units: p.units.as_ref().map(input_amount),
        cost: p.cost.as_ref().map(input_cost),
        price: p.price.as_ref().map(input_amount),
        meta: input_meta(&p.meta),
    }
}

fn input_entry(d: &wit::InputDirective) -> ffi::InputEntry {
    use ffi::InputEntry as E;
    use wit::InputDirective as I;
    match d {
        I::Transaction(t) => E::Transaction {
            date: t.date.clone(),
            flag: t.flag.clone(),
            payee: t.payee.clone(),
            narration: t.narration.clone(),
            tags: t.tags.clone(),
            links: t.links.clone(),
            postings: t.postings.iter().map(input_posting).collect(),
            meta: input_meta(&t.meta),
        },
        I::Open(o) => E::Open {
            date: o.date.clone(),
            account: o.account.clone(),
            currencies: o.currencies.clone(),
            booking: o.booking.clone(),
            meta: input_meta(&o.meta),
        },
        I::Close(c) => E::Close {
            date: c.date.clone(),
            account: c.account.clone(),
            meta: input_meta(&c.meta),
        },
        I::Balance(b) => E::Balance {
            date: b.date.clone(),
            account: b.account.clone(),
            amount: input_amount(&b.amount),
            meta: input_meta(&b.meta),
        },
        I::Pad(p) => E::Pad {
            date: p.date.clone(),
            account: p.account.clone(),
            source_account: p.source_account.clone(),
            meta: input_meta(&p.meta),
        },
        I::Commodity(c) => E::Commodity {
            date: c.date.clone(),
            currency: c.currency.clone(),
            meta: input_meta(&c.meta),
        },
        I::Price(p) => E::Price {
            date: p.date.clone(),
            currency: p.currency.clone(),
            amount: input_amount(&p.amount),
            meta: input_meta(&p.meta),
        },
        I::Event(e) => E::Event {
            date: e.date.clone(),
            event_type: e.event_type.clone(),
            value: e.value.clone(),
            meta: input_meta(&e.meta),
        },
        I::Note(n) => E::Note {
            date: n.date.clone(),
            account: n.account.clone(),
            comment: n.comment.clone(),
            tags: n.tags.clone(),
            links: n.links.clone(),
            meta: input_meta(&n.meta),
        },
        I::Document(doc) => E::Document {
            date: doc.date.clone(),
            account: doc.account.clone(),
            path: doc.path.clone(),
            tags: doc.tags.clone(),
            links: doc.links.clone(),
            meta: input_meta(&doc.meta),
        },
        I::Query(q) => E::Query {
            date: q.date.clone(),
            name: q.name.clone(),
            query_string: q.query_string.clone(),
            meta: input_meta(&q.meta),
        },
        I::Custom(c) => E::Custom {
            date: c.date.clone(),
            custom_type: c.custom_type.clone(),
            values: c.values.iter().map(json_from_meta_value).collect(),
            meta: input_meta(&c.meta),
        },
    }
}

/// `entry.create` — build one directive from typed input.
///
/// Pass the ledger's `use_total_cost_lot_matching` setting through to the
/// builder. Booked totals must be exact under either setting.
pub fn create(entry: &wit::InputDirective, stated_totals: bool) -> Result<wit::Directive, String> {
    let core = ffi::input_entry_to_directive_with(&input_entry(entry), stated_totals)?;
    Ok(directive_from_core(&core, 0, "<created>"))
}

/// `entry.createBatch` — all-or-nothing (first failure fails the call).
pub fn create_batch(
    entries: &[wit::InputDirective],
    stated_totals: bool,
) -> Result<Vec<wit::Directive>, String> {
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| create(e, stated_totals).map_err(|error| format!("entry {}: {error}", i + 1)))
        .collect()
}

/// Keep active account boundaries and in-window entries in source order.
pub fn filter(
    entries: Vec<wit::Directive>,
    begin: &str,
    end: &str,
) -> Result<Vec<wit::Directive>, String> {
    let begin = begin
        .parse::<NaiveDate>()
        .map_err(|_| format!("invalid start date {begin}"))?;
    let end = end
        .parse::<NaiveDate>()
        .map_err(|_| format!("invalid end date {end}"))?;
    let core = convert_entries(&entries, true)?;
    Ok(entries
        .into_iter()
        .zip(core)
        .filter_map(|(entry, d)| {
            let date = d.date();
            let keep = match d {
                Directive::Commodity(_) => false,
                Directive::Open(_) => date < end,
                Directive::Close(_) => date >= begin,
                _ => date >= begin && date < end,
            };
            keep.then_some(entry)
        })
        .collect())
}

// ---- util ----

use crate::exports::rustledger::ledger::util as out_util;

/// `util.types` — static type metadata about this build.
pub fn types_info() -> out_util::TypesInfo {
    let strs = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect();
    out_util::TypesInfo {
        all_directives: strs(&[
            "transaction",
            "balance",
            "open",
            "close",
            "commodity",
            "pad",
            "event",
            "note",
            "document",
            "price",
            "query",
            "custom",
        ]),
        booking_methods: strs(&[
            "STRICT",
            "STRICT_WITH_SIZE",
            "NONE",
            "AVERAGE",
            "FIFO",
            "LIFO",
            "HIFO",
        ]),
        missing: out_util::MissingSentinel {
            description: "Represents a missing/interpolated amount in a posting".to_string(),
            json_representation: "null or {currency_only: string}".to_string(),
        },
        account_types: strs(&ffi::helpers::ACCOUNT_TYPES),
    }
}

/// `util.isEncrypted` — true for `.gpg` / `.asc` files (by extension).
#[must_use]
pub fn is_encrypted(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gpg") || ext.eq_ignore_ascii_case("asc"))
}

/// `util.getAccountType` — the (lowercased) type root of an account name.
#[must_use]
pub fn get_account_type(account: &str) -> String {
    ffi::helpers::account_type(account).to_string()
}

// ---- format ----

/// `format.source` — canonically reformat beancount source (best-effort; parse
/// errors don't abort, since the WIT signature has no error channel).
#[must_use]
pub fn format_source(source: &str) -> String {
    let parsed = rustledger_parser::parse(source);
    rustledger_parser::format::format_source_with_parsed(&parsed, source)
}

/// `format.file` — reformat the file at `path`. On read error the message is
/// returned as the body (the WIT signature has no error channel).
#[must_use]
pub fn format_file(path: &str) -> String {
    match read_file(path) {
        Ok(src) => format_source(&src),
        Err(e) => e,
    }
}

fn format_directives(dirs: &[rustledger_core::Directive]) -> Result<String, String> {
    let config = rustledger_core::format::FormatConfig::default();
    rustledger_parser::format::canonicalize_directives(dirs.iter(), &config)
        .map_err(|e| e.to_string())
}

/// `format.entry` — render one constructed directive to canonical text.
/// `stated_totals` as on [`create`].
pub fn format_entry(entry: &wit::InputDirective, stated_totals: bool) -> Result<String, String> {
    let dir = ffi::input_entry_to_directive_with(&input_entry(entry), stated_totals)?;
    format_directives(std::slice::from_ref(&dir))
}

/// `format.entries` — render constructed directives to canonical text.
/// `stated_totals` as on [`create`].
pub fn format_entries(
    entries: &[wit::InputDirective],
    stated_totals: bool,
) -> Result<String, String> {
    let mut dirs = Vec::with_capacity(entries.len());
    for (i, e) in entries.iter().enumerate() {
        dirs.push(
            ffi::input_entry_to_directive_with(&input_entry(e), stated_totals)
                .map_err(|error| format!("entry {}: {error}", i + 1))?,
        );
    }
    format_directives(&dirs)
}

/// Render LOADED directives to canonical beancount text (3.6.0). The
/// loaded->input down-conversion is the same one `session.from-entries` and
/// `builder.query-entries` use, so an entry that round-trips there renders
/// here. `stated_totals` as on [`create`].
pub fn format_loaded(entries: &[wit::Directive], stated_totals: bool) -> Result<String, String> {
    format_directives(&convert_entries(entries, stated_totals)?)
}

/// A failed conversion invalidates the entire input, including earlier rows.
fn convert_entries(
    entries: &[wit::Directive],
    stated_totals: bool,
) -> Result<Vec<Directive>, String> {
    entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            loaded_to_core(entry, stated_totals).map_err(|e| format!("entry {}: {e}", i + 1))
        })
        .collect()
}

/// WIT lists are proposals, even when they came from a previous load.
/// A snapshot contains only the engine's canonical, rebooked stream.
struct ValidatedSnapshot(Vec<Directive>);

impl ValidatedSnapshot {
    fn from_load(directives: Vec<Directive>, blocked: bool) -> Option<Self> {
        (!blocked).then_some(Self(directives))
    }
}

fn booked_entries(
    entries: &[wit::Directive],
    options: &wit::LedgerOptions,
) -> Result<rustledger_loader::Ledger, wit::Error> {
    use rustledger_core::{Span, Spanned};
    for values in [&options.declared_precision, &options.display_precision] {
        rustledger_loader::validate_precision(values).map_err(simple_error)?;
    }
    let core =
        convert_entries(entries, options.use_total_cost_lot_matching).map_err(simple_error)?;
    let mut directives = Vec::with_capacity(core.len());
    for (i, d) in core.into_iter().enumerate() {
        // The loader restores inferred amounts before checking exact balance.
        // Keep the host's one-based index through sorting for diagnostics
        // and clamp provenance. These positions never become file locations.
        directives.push(Spanned::new(d, Span::new(i + 1, i + 2)));
    }
    let mut opts = rustledger_loader::Options::default();
    for (name, value) in [
        ("name_assets", &options.name_assets),
        ("name_liabilities", &options.name_liabilities),
        ("name_equity", &options.name_equity),
        ("name_income", &options.name_income),
        ("name_expenses", &options.name_expenses),
        ("booking_method", &options.booking_method),
    ] {
        opts.set(name, value);
    }
    for (name, value) in journal_settings!(options) {
        opts.set(&name, &value);
    }
    for currency in &options.operating_currency {
        opts.set("operating_currency", currency);
    }
    opts.display_precision
        .extend(options.declared_precision.iter().cloned());
    opts.use_total_cost_lot_matching = options.use_total_cost_lot_matching;
    opts.render_commas = options.render_commas;
    let mut plugins = Vec::new();
    if let Some(names) = &options.raw_plugins {
        opts.plugin_processing_mode = "raw".into();
        for name in names {
            if rustledger_core::BuiltinPlugin::from_module(name).is_none() {
                return Err(simple_error(format!("unknown raw built-in {name:?}")));
            }
            plugins.push((name, None));
        }
    }
    for (name, config) in &options.checks {
        if name.trim().is_empty()
            || (options.raw_plugins.is_some()
                && config.is_none()
                && rustledger_core::BuiltinPlugin::from_module(name).is_some())
        {
            return Err(simple_error(format!("invalid check declaration {name:?}")));
        }
        plugins.push((name, config.as_deref()));
    }
    opts.declare_plugins(
        plugins
            .iter()
            .map(|(name, config)| (name.as_str(), *config)),
    );
    let plugins = plugins
        .into_iter()
        .map(|(name, config)| rustledger_loader::Plugin {
            force_python: name.starts_with("python:"),
            name: name.strip_prefix("python:").unwrap_or(name).to_owned(),
            config: config.map(str::to_owned),
            span: Span::ZERO,
            file_id: usize::from(rustledger_core::SYNTHESIZED_FILE_ID),
        })
        .collect();
    let raw = rustledger_loader::LoadResult {
        directives,
        options: opts,
        plugins,
        source_map: rustledger_loader::SourceMap::new(),
        errors: vec![],
        display_context: Default::default(),
    };
    rustledger_loader::process_for_diagnostics(raw, &rustledger_loader::LoadOptions::default())
        .map_err(|e| simple_error(e.to_string()))
}

fn entry_diagnostic(e: &rustledger_loader::LedgerError) -> wit::Error {
    let mut diagnostic = error(ffi::helpers::ledger_error_to_ffi(e));
    if let Some((i, _)) = e.source_span.filter(|(i, _)| *i > 0) {
        diagnostic.message = format!("entry {i}: {}: {}", e.code, e.message);
    }
    diagnostic
}

fn default_entry_options(stated_totals: bool) -> wit::LedgerOptions {
    let mut opts = options(ffi::LedgerOptions::default());
    opts.use_total_cost_lot_matching = stated_totals;
    opts
}

/// A loaded WIT `directive` back to a core one: the one ingress every surface
/// that takes loaded directives back shares (`format-loaded`, `clamp`,
/// `query-entries`, a session from entries, `dedup`).
///
/// Loaded entries follow the same exact cost checks as [`create`].
fn loaded_to_core(
    d: &wit::Directive,
    stated_totals: bool,
) -> Result<rustledger_core::Directive, String> {
    // A WIT list can repeat a key. Reject the ambiguity before mapping
    // it to a dictionary, which would silently retain only the last value.
    let check_keys = |fields: &[(String, wit::MetaValue)]| {
        let mut keys = std::collections::HashSet::new();
        for (name, _) in fields {
            if !keys.insert(name) {
                return Err(format!("duplicate metadata key {name}"));
            }
        }
        Ok(())
    };
    check_keys(&dir_meta(d).user)?;
    if let wit::Directive::Transaction(t) = d {
        for p in &t.postings {
            check_keys(&p.meta)?;
        }
    }
    ffi::input_entry_to_directive_with(&loaded_directive_to_input(d), stated_totals)
}

// ---- builder: clamp (WIT loaded directives -> core -> ops::clamp -> WIT) ----

fn dir_meta(d: &wit::Directive) -> &wit::Meta {
    use wit::Directive as D;
    match d {
        D::Transaction(t) => &t.meta,
        D::Open(o) => &o.meta,
        D::Close(c) => &c.meta,
        D::Balance(b) => &b.meta,
        D::Pad(p) => &p.meta,
        D::Commodity(c) => &c.meta,
        D::Price(p) => &p.meta,
        D::Event(e) => &e.meta,
        D::Note(n) => &n.meta,
        D::Document(doc) => &doc.meta,
        D::Query(q) => &q.meta,
        D::Custom(c) => &c.meta,
    }
}

fn loaded_meta(m: &wit::Meta) -> std::collections::HashMap<String, Json> {
    // Drop source location (filename/lineno/hash); keep user key/values. The
    // user pairs have the same shape as an input entry's meta.
    input_meta(&m.user)
}

fn loaded_cost_to_input(c: &wit::Cost) -> ffi::InputCost {
    ffi::InputCost {
        number: c.number.as_ref().map(input_cost_number),
        currency: c.currency.clone(),
        date: c.date.clone(),
        label: c.label.clone(),
        merge: c.merge,
    }
}

fn loaded_posting_to_input(p: &wit::Posting) -> ffi::InputPosting {
    ffi::InputPosting {
        flag: p.flag.clone(),
        account: p.account.clone(),
        units: p.units.as_ref().map(input_amount),
        cost: p.cost.as_ref().map(loaded_cost_to_input),
        price: p.price.as_ref().map(input_amount),
        meta: input_meta(&p.meta),
    }
}

/// A loaded WIT `directive` -> `InputEntry`, so it can be reconstructed into a
/// core `Directive` via `input_entry_to_directive` (dropping the source-location
/// metadata, which is re-derived on output).
fn loaded_directive_to_input(d: &wit::Directive) -> ffi::InputEntry {
    use ffi::InputEntry as E;
    use wit::Directive as D;
    match d {
        D::Transaction(t) => E::Transaction {
            date: t.date.clone(),
            flag: t.flag.clone(),
            payee: t.payee.clone(),
            narration: t.narration.clone(),
            tags: t.tags.clone(),
            links: t.links.clone(),
            postings: t.postings.iter().map(loaded_posting_to_input).collect(),
            meta: loaded_meta(&t.meta),
        },
        D::Open(o) => E::Open {
            date: o.date.clone(),
            account: o.account.clone(),
            currencies: o.currencies.clone(),
            booking: o.booking.clone(),
            meta: loaded_meta(&o.meta),
        },
        D::Close(c) => E::Close {
            date: c.date.clone(),
            account: c.account.clone(),
            meta: loaded_meta(&c.meta),
        },
        D::Balance(b) => E::Balance {
            date: b.date.clone(),
            account: b.account.clone(),
            amount: input_amount(&b.amount),
            meta: loaded_meta(&b.meta),
        },
        D::Pad(p) => E::Pad {
            date: p.date.clone(),
            account: p.account.clone(),
            source_account: p.source_account.clone(),
            meta: loaded_meta(&p.meta),
        },
        D::Commodity(c) => E::Commodity {
            date: c.date.clone(),
            currency: c.currency.clone(),
            meta: loaded_meta(&c.meta),
        },
        D::Price(p) => E::Price {
            date: p.date.clone(),
            currency: p.currency.clone(),
            amount: input_amount(&p.amount),
            meta: loaded_meta(&p.meta),
        },
        D::Event(e) => E::Event {
            date: e.date.clone(),
            event_type: e.event_type.clone(),
            value: e.value.clone(),
            meta: loaded_meta(&e.meta),
        },
        D::Note(n) => E::Note {
            date: n.date.clone(),
            account: n.account.clone(),
            comment: n.comment.clone(),
            tags: n.tags.clone(),
            links: n.links.clone(),
            meta: loaded_meta(&n.meta),
        },
        D::Document(doc) => E::Document {
            date: doc.date.clone(),
            account: doc.account.clone(),
            path: doc.path.clone(),
            tags: doc.tags.clone(),
            links: doc.links.clone(),
            meta: loaded_meta(&doc.meta),
        },
        D::Query(q) => E::Query {
            date: q.date.clone(),
            name: q.name.clone(),
            query_string: q.query_string.clone(),
            meta: loaded_meta(&q.meta),
        },
        D::Custom(c) => E::Custom {
            date: c.date.clone(),
            custom_type: c.custom_type.clone(),
            // `values` are now `typed-value`; the input DTO re-derives the type
            // from the value, so unwrap to the inner `meta-value`.
            values: c
                .values
                .iter()
                .map(|tv| json_from_meta_value(&tv.value))
                .collect(),
            meta: loaded_meta(&c.meta),
        },
    }
}

/// `entry.clamp` — clamp loaded directives to `[begin, end)` via the typed
/// [`rustledger_ops::clamp::clamp_indexed`].
///
/// In-window entries and carried-forward prices use the rebooked
/// directives, with original provenance recovered through the source index;
/// only the synthesized opening-balance / earnings summaries and the
/// conversions entry are built fresh (with the `<clamped>` sentinel). This matches `SessionState::clamp` so the
/// stateless and session clamp paths produce the same result — the divergence
/// that the JSON `clamp_entries` workaround left open (#1425).
pub fn clamp(
    entries: Vec<wit::Directive>,
    begin: &str,
    end: &str,
    stated_totals: bool,
) -> Result<Vec<wit::Directive>, String> {
    let booked =
        booked_entries(&entries, &default_entry_options(stated_totals)).map_err(|e| e.message)?;
    if let Some(e) = booked.errors.iter().find(|e| {
        e.blocks_queries()
            || (e.is_validation_finding()
                && rustledger_loader::LedgerError::validation_blocks_reports(&e.code))
    }) {
        return Err(entry_diagnostic(e).message);
    }
    if let Some(e) = booked.query_refusal() {
        return Err(e.message);
    }
    let (core, indices): (Vec<_>, Vec<_>) = booked
        .directives
        .into_iter()
        .map(|s| (s.value, s.span.start().checked_sub(1)))
        .unzip();
    let clamped = rustledger_ops::clamp::clamp_indexed(
        &core,
        begin
            .parse()
            .map_err(|_| format!("invalid start date {begin}"))?,
        end.parse().map_err(|_| format!("invalid end date {end}"))?,
        &rustledger_ops::clamp::ClampAccounts::default(),
    )
    .map_err(|e| e.to_string())?;
    Ok(clamped
        .into_iter()
        .map(
            |(d, src)| match src.and_then(|i| indices[i]).and_then(|i| entries.get(i)) {
                Some(original) => {
                    let meta = dir_meta(original);
                    directive_from_core(&d, meta.lineno, &meta.filename)
                }
                None => directive_from_core(&d, 0, "<clamped>"),
            },
        )
        .collect())
}

/// Run a BQL query against an already-loaded directive set (#1423).
/// The typed counterpart to `filter`/`clamp`: converts the WIT directives to
/// core, expands pads (as the source-based query does), then runs the query —
/// so the embedder queries the directives it holds with no re-parse/re-render.
///
/// Invalid entries fail the entire query.
pub fn query_entries(
    entries: &[wit::Directive],
    query_str: &str,
    stated_totals: bool,
) -> out::QueryResult {
    SessionState::from_entries_with_options(entries, default_entry_options(stated_totals))
        .query(query_str)
}

// ---- stateful ledger handle (`resource session`, #1421) -------------------
//
// Normalizes the source and file load paths into one held state so the
// `query`/`filter`/`clamp` methods don't care which produced it. The win over
// the free functions: these run against the held *core* directives, so they
// never re-parse source nor round-trip a directive list through the host.

/// Check the `booking_method` held options carry (#2911). It is read back,
/// exactly as given, through the loader's `Options`, so it is held to the
/// option's own rule: the exact method name, as in beancount (`"FIFO "` and
/// `"fifo"` are rejected, as there). Only an empty value, as a
/// zero-initialized record from a guest language holds, is the default, as
/// [`sanitize_options`] treats an empty root. Any other value the loader
/// rejects is reported, quoted as the host sent it, and replaced by the
/// default, so it cannot silently change what a query realizes with, and
/// `info()` echoes the method used.
fn held_booking_method(options: &mut wit::LedgerOptions) -> Option<wit::Error> {
    let default = rustledger_loader::LoadOptions::default().booking_method;
    if options.booking_method.is_empty() {
        options.booking_method = default.to_string();
        return None;
    }
    let mut checked = rustledger_loader::Options::new();
    checked.set("booking_method", &options.booking_method);
    if checked.warnings.is_empty() {
        return None;
    }
    let code = checked.warnings[0].code;
    let given = std::mem::replace(&mut options.booking_method, default.to_string());
    Some(held_option_error(
        code,
        format!(
            "invalid booking_method {given:?} (expected the exact method name, e.g. FIFO); \
             using the default {default}"
        ),
    ))
}

/// An invalid value in held options, as an error with the code the loader
/// gives the same option value in a ledger (E7002), so a host can match it
/// by code as it matches an option diagnostic from a load.
fn held_option_error(code: &str, message: String) -> wit::Error {
    let mut error = simple_error(message);
    error.code = Some(code.to_string());
    error
}

/// Replace empty `name-*` roots in host-supplied options with their
/// defaults: an empty root can never classify an account, so a
/// zero-initialized record from a guest language would silently break
/// every `POSSIGN`/`ACCOUNT_SORTKEY` result with no diagnostic (deep
/// review of #1805). The loader checks the resulting names for conflicts.
fn sanitize_options(mut provided: wit::LedgerOptions) -> wit::LedgerOptions {
    let defaults = options(ffi::LedgerOptions::default());
    let fix = |field: &mut String, default: String| {
        if field.is_empty() {
            *field = default;
        }
    };
    fix(&mut provided.name_assets, defaults.name_assets);
    fix(&mut provided.name_liabilities, defaults.name_liabilities);
    fix(&mut provided.name_equity, defaults.name_equity);
    fix(&mut provided.name_income, defaults.name_income);
    fix(&mut provided.name_expenses, defaults.name_expenses);
    provided
}

/// Held state behind a `session` resource: the booked core directives + their
/// per-directive provenance, plus the load metadata, normalized across the
/// source and file load paths. Errors are pre-converted to WIT form (the file
/// path's failure case has only a message, not a rich `ffi::Error`).
pub struct SessionState {
    snapshot: Option<ValidatedSnapshot>,
    lines: Vec<u32>,
    files: Vec<String>,
    /// What `info()` lists: the load's errors, then its option diagnostics.
    errors: Vec<wit::Error>,
    /// What a query lists: `errors`, with the option diagnostics as a query
    /// lists them, the refusal of a rejected `booking_method` in place of
    /// its plain E7002 (`rustledger_loader::Ledger::query_option_errors`,
    /// #2911, #2929).
    query_errors: Vec<wit::Error>,
    options: wit::LedgerOptions,
    /// The ledger's padding (`rustledger_loader::Options::padding`), for the
    /// padding a query inserts: its `tolerance_multiplier` (a difference
    /// within a balance's tolerance is not padded, #2901), and none in raw
    /// mode unless declared (#3239). Held entries carry no mode in the WIT
    /// options, so they pad as the default mode does.
    padding: rustledger_booking::Padding,
    plugins: Vec<ffi::Plugin>,
    includes: Vec<(String, u32)>,
    /// Pad-expanded directives for querying, computed once on first `query`.
    padded: std::cell::OnceCell<Vec<rustledger_core::Directive>>,
    /// Each held directive's span and file id, so a query resolves its
    /// `filename` / `lineno` / `location` columns (#2825). Empty for held
    /// entries, which have no source.
    spans: Vec<(rustledger_core::Span, u16)>,
    /// The files the directives came from; empty for held entries.
    source_map: rustledger_loader::SourceMap,
    /// The pad-expanded, spanned stream `query` runs on, built once.
    padded_spanned: std::cell::OnceCell<Vec<rustledger_core::Spanned<rustledger_core::Directive>>>,
    /// `#balances.discrepancy`, recomputed from the sources the first time a
    /// query reads it and kept for the session (#2823).
    discrepancies: std::sync::OnceLock<Vec<rustledger_loader::BalanceDiscrepancy>>,
    /// The plugins the session ran on top of the file's own (`from_file`'s
    /// `plugins`), so the discrepancy rerun runs them too and validates the
    /// data the queries see.
    session_plugins: Vec<String>,
    /// The tables this session's `CREATE TABLE`s made, there for its later
    /// queries (#2579). Each `query` builds a fresh executor over the held
    /// directives and lends it these.
    created_tables: std::cell::RefCell<rustledger_query::executor::CreatedTables>,
}

/// Rebuild each held directive's `(span, file_id)` from the line and file the
/// session tracks for it, so a query resolves its source columns (#2825).
///
/// The span starts at the directive's line, which is all the directive-level
/// columns read; a posting's own columns come from the posting's span, which
/// the directive carries. A `(file, line)` that is one of `source_map`'s
/// placeholder locations (a load-time plugin's, such as `<auto_accounts>`, 0)
/// gets that placeholder's id, so it reads as the CLI reads it. Any other
/// directive whose file is not in `source_map`, or whose line is 0 (one a
/// session plugin synthesized), is synthesized: its source columns read NULL.
fn spans_from_lines(
    lines: &[u32],
    files: &[String],
    source_map: &rustledger_loader::SourceMap,
    placeholders: &std::collections::HashSet<(String, u32)>,
) -> Vec<(rustledger_core::Span, u16)> {
    let ids: std::collections::HashMap<String, usize> = source_map
        .files()
        .iter()
        .enumerate()
        .map(|(id, f)| (f.path.display().to_string(), id))
        .collect();
    lines
        .iter()
        .zip(files)
        .map(|(&line, file)| {
            ids.get(file)
                .and_then(|&id| {
                    let start = source_map.get(id)?.line_start(line as usize)?;
                    Some((
                        rustledger_core::Span::new(start, start),
                        u16::try_from(id).ok()?,
                    ))
                })
                .or_else(|| {
                    placeholders.contains(&(file.clone(), line)).then(|| {
                        (
                            rustledger_core::Span::ZERO,
                            source_map.placeholder_file_id(std::path::Path::new(file), line),
                        )
                    })
                })
                .unwrap_or((
                    rustledger_core::Span::ZERO,
                    rustledger_core::SYNTHESIZED_FILE_ID,
                ))
        })
        .collect()
}

impl SessionState {
    /// Parse + book from source text (single synthetic `<stdin>` filename).
    pub fn from_source(source: &str) -> Self {
        let loaded = ffi::helpers::load_query_source(source);
        let files = vec![STDIN_NAME.to_string(); loaded.directives.len()];
        let spans = loaded
            .spanned_directives
            .iter()
            .map(|s| (s.span, s.file_id))
            .collect();
        let query_blocked = loaded.blocks_queries();
        Self {
            snapshot: ValidatedSnapshot::from_load(loaded.directives, query_blocked),
            lines: loaded.directive_lines,
            files,
            // The load's errors, then its option diagnostics (#2929), as a
            // load lists them and as a query does, in the file the entries
            // are in.
            query_errors: named_source(
                loaded
                    .errors
                    .iter()
                    .chain(&loaded.query_option_errors)
                    .cloned()
                    .map(error)
                    .collect(),
                STDIN_NAME,
            ),
            errors: named_source(
                loaded
                    .errors
                    .into_iter()
                    .chain(loaded.validation_errors)
                    .chain(loaded.option_errors)
                    .map(error)
                    .collect(),
                STDIN_NAME,
            ),
            options: options(loaded.options),
            padding: loaded.padding,
            plugins: loaded.plugins,
            includes: loaded
                .includes
                .into_iter()
                .map(|i| (i.path, i.lineno))
                .collect(),
            padded: std::cell::OnceCell::new(),
            spans,
            source_map: loaded.source_map,
            padded_spanned: std::cell::OnceCell::new(),
            discrepancies: std::sync::OnceLock::new(),
            session_plugins: Vec::new(),
            created_tables: std::cell::RefCell::default(),
        }
    }

    /// Hold an already-loaded directive set (WIT 3.4.0, `from-entries`).
    /// The typed counterpart to `builder.query-entries`'s conversion step:
    /// wire directives convert to core ONCE here, and every subsequent
    /// method call runs against the held core list with no re-marshaling.
    /// One conversion error blocks all calculations over this session.
    pub fn from_entries(entries: &[wit::Directive]) -> Self {
        // Held entries carry no ledger options (they were stripped at
        // the original load); defaults here match what a stand-alone
        // directive set implies. Embedders holding the original load's
        // options should use `from_entries_with_options` (#1766).
        Self::from_entries_with_options(entries, options(ffi::LedgerOptions::default()))
    }

    /// `from_entries` with the ledger's options attached (WIT 3.7.0,
    /// #1766). What the held options DO today: `query` builds its
    /// account classifier from the `name-*` roots (BQL
    /// `POSSIGN`/`ACCOUNT_SORTKEY` on renamed-root ledgers),
    /// `info()` echoes the full record, and `format` (3.8.0) renders
    /// with the held `display_precision`. The loader applies the original
    /// booking method and account names when it replays the journal.
    ///
    /// Empty root fields use the defaults. The loader rejects invalid or
    /// duplicated account roots before publishing a financial snapshot.
    pub fn from_entries_with_options(
        entries: &[wit::Directive],
        options: wit::LedgerOptions,
    ) -> Self {
        let mut options = sanitize_options(options);
        let mut seen = std::collections::HashSet::new();
        options.checks.retain(|(name, config)| {
            seen.insert(rustledger_loader::CheckIdentity::new(
                name,
                config.as_deref(),
            ))
        });
        let checked = match held_booking_method(&mut options) {
            Some(error) => Err(error),
            None => booked_entries(entries, &options),
        };
        let (snapshot, errors, query_errors) = match checked {
            Ok(ledger) => {
                // Use the same distinction as source and file queries. Info
                // also carries late validation findings such as balances.
                let mut errors = Vec::new();
                let mut query_errors = Vec::new();
                for e in &ledger.errors {
                    if rustledger_validate::is_advisory_only_code(&e.code) {
                        continue;
                    }
                    let diagnostic = entry_diagnostic(e);
                    if !e.is_validation_finding() || e.blocks_queries() {
                        query_errors.push(diagnostic.clone());
                    }
                    errors.push(diagnostic);
                }
                for e in ledger.query_option_errors() {
                    let diagnostic = entry_diagnostic(&e);
                    query_errors.push(diagnostic.clone());
                    errors.push(diagnostic);
                }
                let snapshot = (!ledger.blocks_queries()).then(|| {
                    ValidatedSnapshot(ledger.directives.into_iter().map(|s| s.value).collect())
                });
                (snapshot, errors, query_errors)
            }
            Err(error) => (None, vec![error.clone()], vec![error]),
        };
        let n = snapshot.as_ref().map_or(0, |s| s.0.len());
        Self {
            snapshot,
            lines: vec![0; n],
            files: vec!["<entries>".to_string(); n],
            query_errors,
            errors,
            padding: rustledger_booking::Padding::new(
                options
                    .raw_plugins
                    .as_ref()
                    .is_none_or(|names| names.iter().any(|name| name == "beancount.ops.pad")),
            ),
            plugins: options
                .raw_plugins
                .iter()
                .flatten()
                .map(|name| ffi::Plugin {
                    name: name.clone(),
                    config: None,
                })
                .chain(options.checks.iter().map(|(name, config)| ffi::Plugin {
                    name: name.clone(),
                    config: config.clone(),
                }))
                .collect(),
            options,
            includes: vec![],
            padded: std::cell::OnceCell::new(),
            spans: Vec::new(),
            source_map: rustledger_loader::SourceMap::new(),
            padded_spanned: std::cell::OnceCell::new(),
            discrepancies: std::sync::OnceLock::new(),
            session_plugins: Vec::new(),
            created_tables: std::cell::RefCell::default(),
        }
    }

    /// Parse + book from a file path. Mirrors the free `load_file`'s handling
    /// (path-security flag inversion, requested-plugin pass, per-directive
    /// file provenance); a load failure becomes an empty ledger whose single
    /// error carries the message.
    pub fn from_file(path: &str, allow_unrestricted_includes: bool, plugins: &[String]) -> Self {
        let path_security = !allow_unrestricted_includes;
        match ffi::helpers::load_file_with_fs(std::path::Path::new(path), path_security, None, true)
        {
            Ok(fl) => {
                let (fl, session_plugins, query_blocked) = run_file_checks(fl, plugins);
                let errors = fl.errors;
                let padding = fl.padding;
                let (opts, plugin_dtos) = (fl.options, fl.plugins);
                let loaded_files = fl.loaded_files;
                let (directives, mut lines, mut files) =
                    (fl.directives, fl.directive_lines, fl.directive_files);
                let mut placeholders = std::collections::HashSet::new();
                for (i, placeholder) in fl.directive_placeholders.into_iter().enumerate() {
                    if let Some((name, line)) = placeholder {
                        lines[i] = line;
                        files[i].clone_from(&name);
                        placeholders.insert((name, line));
                    }
                }
                let fl_source_map = fl.source_map;
                let spans = spans_from_lines(&lines, &files, &fl_source_map, &placeholders);
                // Entries still carry `<unknown>`, 0 for these, the "generated
                // entry" fingerprint embedders key on, as `load-file` does.
                for (i, (_, file_id)) in spans.iter().enumerate() {
                    if fl_source_map.placeholder(*file_id).is_some()
                        && placeholders.contains(&(files[i].clone(), lines[i]))
                    {
                        lines[i] = 0;
                        files[i] = "<unknown>".to_string();
                    }
                }
                Self {
                    snapshot: ValidatedSnapshot::from_load(directives, query_blocked),
                    lines,
                    files,
                    // The option diagnostics last, once the session plugins
                    // have run, which they must not stop (#2929): as a load
                    // lists them, and as a query does.
                    query_errors: errors
                        .iter()
                        .chain(&fl.query_option_errors)
                        .cloned()
                        .map(error)
                        .collect(),
                    errors: errors
                        .into_iter()
                        .chain(fl.validation_errors)
                        .chain(fl.option_errors)
                        .map(error)
                        .collect(),
                    options: options(opts),
                    padding,
                    plugins: plugin_dtos,
                    includes: loaded_files.into_iter().map(|p| (p, 0)).collect(),
                    padded: std::cell::OnceCell::new(),
                    spans,
                    source_map: fl_source_map,
                    padded_spanned: std::cell::OnceCell::new(),
                    discrepancies: std::sync::OnceLock::new(),
                    session_plugins,
                    created_tables: std::cell::RefCell::default(),
                }
            }
            Err(e) => Self {
                snapshot: None,
                lines: vec![],
                files: vec![],
                query_errors: vec![simple_error(e.clone())],
                errors: vec![simple_error(e)],
                options: options(ffi::LedgerOptions::default()),
                padding: rustledger_booking::Padding::DEFAULT,
                plugins: vec![],
                includes: vec![],
                padded: std::cell::OnceCell::new(),
                spans: Vec::new(),
                source_map: rustledger_loader::SourceMap::new(),
                padded_spanned: std::cell::OnceCell::new(),
                discrepancies: std::sync::OnceLock::new(),
                session_plugins: Vec::new(),
                created_tables: std::cell::RefCell::default(),
            },
        }
    }

    /// The held directives as WIT, carrying their real line/file provenance.
    fn entries(&self) -> Vec<wit::Directive> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        snapshot
            .0
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let line = self.lines.get(i).copied().unwrap_or(0);
                let file = self.files.get(i).map_or("<unknown>", String::as_str);
                directive_from_core(d, line, file)
            })
            .collect()
    }

    /// The load result the host materializes once (entries/errors/options/...).
    pub fn info(&self) -> out::LoadResult {
        out::LoadResult {
            entries: self.entries(),
            errors: self.errors.clone(),
            options: self.options.clone(),
            plugins: self
                .plugins
                .iter()
                .map(|p| wit::Plugin {
                    name: p.name.clone(),
                    config: p.config.clone(),
                })
                .collect(),
            includes: self
                .includes
                .iter()
                .map(|(path, lineno)| wit::SourceInclude {
                    path: path.clone(),
                    lineno: *lineno,
                })
                .collect(),
        }
    }

    fn require_financial_state(&self) -> Result<&[Directive], String> {
        self.snapshot
            .as_ref()
            .map(|s| s.0.as_slice())
            .ok_or_else(|| {
                self.query_errors
                    .iter()
                    .map(|e| e.message.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
    }

    fn report_state(&self) -> Result<&[Directive], String> {
        let entries = self.require_financial_state()?;
        if let Some(e) = self.errors.iter().find(|e| {
            e.code
                .as_deref()
                .is_some_and(rustledger_loader::LedgerError::validation_blocks_reports)
        }) {
            return Err(format!(
                "{}: {}",
                e.code.as_deref().unwrap_or("validation"),
                e.message
            ));
        }
        Ok(entries)
    }

    /// Run a BQL query against the held ledger (no re-parse).
    pub fn query(&self, query_str: &str) -> out::QueryResult {
        let Some(snapshot) = &self.snapshot else {
            return out::QueryResult {
                columns: vec![],
                rows: vec![],
                errors: self.query_errors.clone(),
            };
        };
        let directives = self.padded_spanned.get_or_init(|| {
            rustledger_booking::merge_with_padding_spanned(
                &rustledger_query::executor::spanned_from_parts(&snapshot.0, &self.spans),
                self.padding.clone(),
            )
        });
        let mut result = run_query_with_tables(
            directives,
            &self.source_map,
            rustledger_query::executor::LedgerContext {
                account_types: self.account_types(),
                booking_method: booking_method_from(&self.options.booking_method),
                summary_accounts: summary_accounts_from(&summary_options!(self.options)),
                journal: self.journal_options(),
                balance_discrepancies:
                    rustledger_query::executor::BalanceDiscrepancies::recomputed_from(
                        &self.source_map,
                        self.rerun_options(),
                        &self.discrepancies,
                    ),
            },
            query_str,
            Some(&self.created_tables),
        );
        // The non-blocking load errors still reach the caller, ahead of the
        // query's own.
        result
            .errors
            .splice(0..0, self.query_errors.iter().cloned());
        result
    }

    /// The load options the discrepancy rerun uses: the session's plugins
    /// run after the file's own, as `from_file` ran them, so the rerun
    /// validates the data the session's queries see (#2823).
    fn rerun_options(&self) -> rustledger_loader::LoadOptions {
        rustledger_loader::LoadOptions {
            extra_plugins: self
                .session_plugins
                .iter()
                .map(|name| rustledger_loader::ExtraPlugin {
                    name: name.clone(),
                    config: None,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn journal_options(&self) -> rustledger_query::executor::JournalOptions {
        rustledger_query::executor::JournalOptions {
            use_total_cost_lot_matching: self.options.use_total_cost_lot_matching,
            display_precision: self.options.declared_precision.iter().cloned().collect(),
            operating_currency: self.options.operating_currency.clone(),
            render_commas: self.options.render_commas,
            raw_plugins: self.options.raw_plugins.clone(),
            checks: self.options.checks.clone(),
            settings: journal_settings!(self.options),
        }
    }

    /// The held options' account-root classifier — the single place the
    /// session turns its `name-*` roots into an [`rustledger_core::AccountTypes`], shared by
    /// `query` (BQL classification), `clamp` (summary classification) and
    /// `budget` (income-vs-expense sign normalization and total bucketing).
    fn account_types(&self) -> rustledger_core::AccountTypes {
        rustledger_core::AccountTypes {
            assets: self.options.name_assets.clone(),
            liabilities: self.options.name_liabilities.clone(),
            equity: self.options.name_equity.clone(),
            income: self.options.name_income.clone(),
            expenses: self.options.name_expenses.clone(),
        }
    }

    /// The held options' clamp configuration (#1806): the account-root
    /// classifier, the `account_previous_balances` / `_earnings` summary
    /// account names, and the `account_current_conversions` /
    /// `conversion_currency` of the conversions entry at the window's end.
    /// So `session.clamp` books into the ledger's OWN accounts, where the
    /// options-less builder free `clamp` falls back to beancount defaults.
    fn clamp_accounts(&self) -> rustledger_ops::clamp::ClampAccounts {
        // Leaves under `name_equity`, as beancount's options map holds them
        // (#2408), resolved the one way BQL's summaries resolve them.
        let summary = summary_accounts_from(&summary_options!(self.options));
        rustledger_ops::clamp::ClampAccounts {
            types: self.account_types(),
            previous_balances: summary.previous_balances,
            previous_earnings: summary.previous_earnings,
            // The held ledger's effective method, as its load resolved it.
            booking_method: booking_method_from(&self.options.booking_method),
            current_conversions: summary.current_conversions,
            conversion_currency: summary.conversion_currency,
        }
    }

    /// Keep only directives within `[begin, end)`. Reuses the free `filter`'s
    /// date predicate over the held directives (filter is lossless).
    pub fn filter(&self, begin: &str, end: &str) -> Result<Vec<wit::Directive>, String> {
        self.require_financial_state()?;
        filter(self.entries(), begin, end)
    }

    /// Clamp to `[begin, end)`, running `rustledger_ops::clamp` **directly on
    /// the held core directives** — no WIT -> core -> WIT round-trip, the value
    /// the resource exists to deliver (#1421).
    /// Flag duplicate candidates against the HELD directives using the
    /// batch canonical (`rustledger_ops::dedup::find_fuzzy_duplicates`),
    /// which precomputes each held transaction's comparison key once —
    /// per-candidate matching would rebuild every key for every candidate.
    /// Same matcher as `rledger extract --existing`, unscoped (the session
    /// has no importer account): a shared id link with the same first-posting
    /// account, commodity and amount, or the same date and the same
    /// first-posting account, commodity and amount with similar
    /// payee/narration text. Held transactions are a multiset — each flags
    /// at most one candidate (#2421). One bool per
    /// candidate, in input order.
    pub fn dedup(&self, candidates: &[wit::Directive]) -> Result<Vec<bool>, String> {
        let booked = self.require_financial_state()?;
        let cores = convert_entries(candidates, self.options.use_total_cost_lot_matching)?;
        let matches = rustledger_ops::dedup::find_fuzzy_duplicates(
            &cores,
            booked,
            &rustledger_ops::dedup::FuzzyDedupConfig::default(),
        );
        let mut flags = vec![false; candidates.len()];
        for item in matches {
            flags[item.new_index] = true;
        }
        Ok(flags)
    }

    /// Render the held directives to canonical text honoring the ledger's
    /// display precision (WIT 3.8.0, #1766) — the options-aware rendering
    /// `format.format-loaded` can't do (a bare directive list carries no
    /// options). Builds the `DisplayContext` with the canonical
    /// [`rustledger_core::DisplayContext::from_directives`] (the exact
    /// builder the CLI's loader uses: amount-scan inference, then the held
    /// options' `display_precision` overrides, then per-commodity
    /// `precision:` metadata) and renders through the same
    /// `canonicalize_directives` path as the free `format` interface —
    /// only the config differs. `render_commas` IS honored here: this path
    /// holds the ledger's options, and a grouped numeral is something every
    /// conforming reader must accept (the grammar admits it), so the parser —
    /// not the file — is the machine boundary. `rledger format` groups only
    /// when given `--ledger <root>`, which is how it brings a ledger's options
    /// into scope; bare `rledger format <file>` has none and emits ungrouped
    /// text.
    pub fn format(&self) -> Result<String, String> {
        let booked = self.require_financial_state()?;
        // The session holds the ledger's options, so this path can honor
        // `render_commas` on disk — the boundary a machine consumer crosses is
        // the PARSER, and the grammar admits grouped numerals. (Contrast the
        // csv/json surfaces, whose consumers have no grammar; those stay
        // separator-free unconditionally.) `rledger format` still passes
        // `false` because it is a per-file text transform with no options in
        // scope; giving it a context is a separate decision about whether
        // `format` becomes a ledger operation.
        let ctx = rustledger_core::DisplayContext::from_directives(
            booked.iter(),
            self.options
                .display_precision
                .iter()
                .map(|(c, p)| (c.as_str(), *p)),
            self.options.render_commas,
        );
        let config = rustledger_core::format::FormatConfig {
            number_display: Some(ctx),
            ..Default::default()
        };
        let mut text = String::new();
        self.journal_options()
            .write_header(
                &mut text,
                &self.account_types(),
                booking_method_from(&self.options.booking_method),
            )
            .map_err(|e| e.to_string())?;
        let body = rustledger_parser::format::canonicalize_directives(booked.iter(), &config)
            .map_err(|e| e.to_string())?;
        text.push_str(&body);
        Ok(text)
    }

    /// The account-type root for `account`, honoring this ledger's
    /// `name_assets` … `name_expenses` renames (WIT 3.11.0, #1964).
    ///
    /// The free `util.get-account-type` classifies with hardcoded English
    /// roots, so on a ledger that renames Expenses it answers "unknown" while
    /// `report balsheet` — which classifies through
    /// [`rustledger_core::AccountTypes`], the canonical AGENTS.md names —
    /// gets it right. Same ledger, different answers depending on the surface
    /// asked. That utility cannot fix it: its interface holds no ledger. A
    /// session does, so this one goes through the canonical.
    ///
    /// Returns the canonical lowercase kind — `assets`, `liabilities`,
    /// `equity`, `income`, `expenses`, or `unknown` — exactly the vocabulary
    /// `util.get-account-type` already returns, so a caller can swap one for
    /// the other without re-reading the strings. `AccountTypes::root_name` is
    /// the inverse when the ledger's own display name is wanted.
    pub fn account_type(&self, account: &str) -> String {
        let types = rustledger_core::AccountTypes {
            assets: self.options.name_assets.clone(),
            liabilities: self.options.name_liabilities.clone(),
            equity: self.options.name_equity.clone(),
            income: self.options.name_income.clone(),
            expenses: self.options.name_expenses.clone(),
        };
        types
            .kind(account)
            .map_or_else(|| "unknown".to_string(), |k| k.as_str().to_string())
    }

    /// Report over the same validated snapshot as the other financial methods.
    pub fn performance(&self, json: &str) -> Result<String, String> {
        let booked = self.report_state()?;
        let mut request: rustledger_query::performance::Request =
            serde_json::from_str(json).map_err(|e| format!("invalid performance request: {e}"))?;
        request.resolve_currency(&self.options.operating_currency)?;
        let directives = self
            .padded
            .get_or_init(|| rustledger_booking::merge_with_padding(booked, self.padding.clone()));
        let warnings = self
            .errors
            .iter()
            .map(|e| {
                rustledger_query::performance::validation_warning(e.code.as_deref(), &e.message)
            })
            .collect();
        let result =
            rustledger_query::performance::History::new(directives, &request.timezone, &warnings)?
                .calculate(&request)?;
        serde_json::to_string(&result).map_err(|e| e.to_string())
    }

    /// Investment returns over the held ledger (WIT 3.9.0, #1847): the
    /// `rledger report returns` engine over the boundary, so a host charts
    /// returns without re-deriving the cash-flow extraction or the XIRR/TWR
    /// math. Delegates to [`rustledger_query::scope_returns`] — the *same*
    /// composition the CLI's `report returns` calls — over the same interpolated,
    /// pad-expanded stream `query` builds (reused via the `padded` cell; booking is
    /// not required — net units are valued at market), so the two surfaces cannot
    /// compute different figures for one ledger.
    ///
    /// Returns also require successful balance assertions.
    pub fn returns(
        &self,
        investments: &[String],
        income: &[String],
        currency: &str,
        end: &str,
    ) -> Result<out::ReturnsResult, String> {
        let booked = self.report_state()?;
        let end_date: NaiveDate = end
            .parse()
            .map_err(|_| format!("invalid end-date {end:?} (expected YYYY-MM-DD)"))?;
        // Reporting currency: the caller's, else the ledger's first operating
        // currency, else an actionable error (returns are single-currency).
        let reporting_currency = if currency.is_empty() {
            self.options
                .operating_currency
                .first()
                .cloned()
                .ok_or_else(|| {
                    "no reporting currency: pass a currency or set `option \"operating_currency\"`"
                        .to_string()
                })?
        } else {
            currency.to_string()
        };
        let directives = self
            .padded
            .get_or_init(|| rustledger_booking::merge_with_padding(booked, self.padding.clone()));
        let scope = rustledger_returns::Scope::new(investments.to_vec(), income.to_vec());
        let returns =
            rustledger_query::scope_returns(directives, &scope, &reporting_currency, end_date)
                .map_err(|e| e.to_string())?;
        Ok(out::ReturnsResult {
            // usize -> u32: a cash-flow count is one per boundary-crossing
            // posting, so it cannot approach u32::MAX in any real ledger; the
            // saturating clamp is unreachable defensive code, not a lossy path.
            cash_flows: u32::try_from(returns.cash_flows).unwrap_or(u32::MAX),
            invested: returns.invested.to_string(),
            distributions: returns.distributions.to_string(),
            current_value: returns.current_value.to_string(),
            money_weighted: returns.money_weighted,
            time_weighted: returns.time_weighted,
        })
    }

    /// `session.budget` — budgeted vs actual over the held ledger (WIT 3.10.0).
    ///
    /// The engine is [`rustledger_budget`], the same crate the CLI report and
    /// `rledger check`'s E11001 use, so a host cannot get a different answer
    /// from the one `rledger report budget` prints on the same ledger. Nothing
    /// about supersession, calendar anchoring or the pro-rata accrual is
    /// re-derived here; this function only converts.
    ///
    /// Amounts are exact decimal or rational strings, matching `returns` — the boundary does
    /// not display-format, because the host owns locale and precision.
    pub fn budget(
        &self,
        from: &str,
        to: &str,
        children: bool,
        account_filter: &str,
    ) -> Result<out::BudgetResult, String> {
        let booked = self.report_state()?;
        let parse = |s: &str, what: &str| -> Result<NaiveDate, String> {
            s.parse::<NaiveDate>()
                .map_err(|_| format!("invalid {what} {s:?} (expected YYYY-MM-DD)"))
        };
        let from_date = parse(from, "from-date")?;
        let to_date = parse(to, "to-date")?;
        if to_date <= from_date {
            return Err(format!(
                "empty window: to ({to}) must be after from ({from}); the window is \
                 half-open [from, to)"
            ));
        }
        // Padded, like every other balance-computing consumer: pad-synthesized
        // postings are spending as much as any other, and reading the
        // source-faithful stream made the CLI report disagree with `balances`
        // on the very same ledger.
        let directives = self
            .padded
            .get_or_init(|| rustledger_booking::merge_with_padding(booked, self.padding.clone()));
        let types = self.account_types();
        let budgets = rustledger_budget::Budgets::from_directives(directives);
        let filter = (!account_filter.is_empty()).then_some(account_filter);
        // Rows, totals AND warnings from one call. Assembling the warning list
        // here is what let this surface disagree with the CLI about which
        // budgets deserved a complaint, and in what order.
        let cmp = budgets.compare(directives, &types, from_date, to_date, children, filter);

        let amount = |v: Option<rustledger_core::Number>| v.map(|d| d.to_string());
        Ok(out::BudgetResult {
            rows: cmp
                .rows
                .iter()
                .map(|r| out::BudgetRow {
                    account: r.account.as_str().to_string(),
                    currency: r.currency.as_str().to_string(),
                    budgeted: r.budgeted.to_string(),
                    actual: r.actual.to_string(),
                    remaining: r.remaining().to_string(),
                    used: amount(r.used_fraction()),
                })
                .collect(),
            totals: cmp
                .totals
                .iter()
                .map(|t| out::BudgetTotal {
                    // The account TYPE, not the ledger's configured root name:
                    // a host switching on this must not have to know whether
                    // the ledger said `option "name_expenses"`.
                    //
                    // Through `AccountTypeKind::as_str`, the same table
                    // `util.get-account-type` answers from — `format!("{k:?}")`
                    // agreed by coincidence and would have changed the wire the
                    // day someone renamed a variant. A root outside the five is
                    // lowercased too, so two totals can never differ only in
                    // case.
                    // `kind` is a CLOSED vocabulary — the five types plus
                    // "other" — and `root` carries the ledger's own spelling.
                    // Lowercasing an unrecognized root into the same space as
                    // the five made two distinct totals collide on the only key
                    // this record offers.
                    kind: match &t.bucket {
                        rustledger_budget::Bucket::Typed(k) => k.as_str().to_string(),
                        rustledger_budget::Bucket::Other(_) => "other".to_string(),
                    },
                    root: match &t.bucket {
                        rustledger_budget::Bucket::Typed(k) => types.root_name(*k).to_string(),
                        rustledger_budget::Bucket::Other(root) => root.as_str().to_string(),
                    },
                    currency: t.currency.as_str().to_string(),
                    budgeted: t.budgeted.to_string(),
                    actual: t.actual.to_string(),
                    remaining: t.remaining().to_string(),
                    used: amount(t.used_fraction()),
                })
                .collect(),
            // Unreadable budget directives are reported, not fatal: one typo
            // must not cost the host every other budget in the ledger.
            // The same diagnosis the CLI prints, as a stable tag. A host with
            // rows and totals but no explanation for a blank panel is exactly
            // the ambiguity `Empty` exists to remove.
            empty: cmp.empty.map(|e| e.code().to_string()),
            errors: cmp
                .errors
                .into_iter()
                .map(|e| wit::Error {
                    message: format!("{}: {}", e.date, e.reason),
                    code: None,
                    filename: None,
                    line: None,
                    column: None,
                    field: e.account.map(|a| a.as_str().to_string()),
                    entry_index: None,
                    severity: "warning".to_string(),
                    phase: "budget".to_string(),
                })
                .collect(),
        })
    }

    pub fn clamp(&self, begin: &str, end: &str) -> Result<Vec<wit::Directive>, String> {
        let booked = self.report_state()?;
        let begin_date = begin
            .parse()
            .map_err(|_| format!("invalid start date {begin}"))?;
        let end_date = end.parse().map_err(|_| format!("invalid end date {end}"))?;
        // Pass-through entries (in-window directives, carried-forward prices)
        // keep their original filename/lineno via the source index; only the
        // synthesized opening-balance / earnings summaries fall back to the
        // `<clamped>` sentinel. (#1425 — restores provenance that the old
        // `clamp` -> `directive_to_json(d, 0, "<clamped>")` mapping dropped.)
        // The held options drive classification + summary account names
        // (#1806), so a renamed-root ledger clamps into its own accounts.
        let clamped = rustledger_ops::clamp::clamp_indexed(
            booked,
            begin_date,
            end_date,
            &self.clamp_accounts(),
        )
        .map_err(|e| e.to_string())?;
        Ok(clamped
            .into_iter()
            .map(|(d, src)| {
                let (line, file) = src
                    .and_then(|i| self.lines.get(i).copied().zip(self.files.get(i)))
                    .map_or((0, "<clamped>"), |(line, file)| (line, file.as_str()));
                directive_from_core(&d, line, file)
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    //! Field-level correctness of the direct core→WIT conversion
    //! (`directive_from_core`). The cross-binding parity crate
    //! (`rustledger-ffi-component-tests`) only checks entry *counts*; this pins
    //! the actual mapped fields for a comprehensive ledger, and in particular
    //! the metadata-fidelity fix: numeric metadata now surfaces as the typed
    //! `meta-value::number` (the old JSON-DTO path stringified it to
    //! `meta-value::text`).

    use super::{
        cost_number_from_core, dir_meta, directive_from_core, ffi, input_cost_number, wit,
    };
    use rustledger_core::Directive;

    // Covers most directive types, a posting carrying BOTH cost and price, and
    // transaction metadata with a NUMERIC value (`num`) and a STRING value
    // (`note`) — the two whose typing the fix distinguishes.
    const LEDGER: &str = r#"
2024-01-01 open Assets:Stock
2024-01-01 open Assets:Cash
2024-01-01 commodity AAPL
  name: "Apple Inc"
2024-01-15 * "Broker" "Buy shares" #trip ^inv-1
  num: 42.50
  note: "hello"
  Assets:Stock  10 AAPL {150.00 USD} @ 155.00 USD
  Assets:Cash  -1500.00 USD
2024-02-01 balance Assets:Cash  -1500.00 USD
2024-03-01 price AAPL  160.00 USD
2024-03-04 document Assets:Cash "/docs/x.pdf" #dtag ^dlink
2024-03-05 query "recent" "SELECT date, account"
2024-03-06 custom "budget" "groceries" 500.00
2024-12-31 close Assets:Cash
"#;

    fn user_get<'a>(m: &'a wit::Meta, key: &str) -> &'a wit::MetaValue {
        m.user
            .iter()
            .find(|(k, _)| k == key)
            .map_or_else(|| panic!("missing meta key {key}"), |(_, v)| v)
    }

    fn load() -> (Vec<Directive>, Vec<u32>) {
        let loaded = ffi::helpers::load_source(LEDGER);
        let msgs: Vec<String> = loaded.errors.iter().map(|e| e.message.clone()).collect();
        assert!(loaded.errors.is_empty(), "unexpected load errors: {msgs:?}");
        (loaded.directives, loaded.directive_lines)
    }

    /// Every directive's `meta` carries the source location we passed in, and a
    /// non-empty hash matching `compute_directive_hash` (proves the meta record
    /// is wired through `directive_from_core`/`meta_from_core`).
    #[test]
    fn meta_source_location_and_hash_wired() {
        let (dirs, lines) = load();
        assert!(!dirs.is_empty());
        for (d, &line) in dirs.iter().zip(&lines) {
            let w = directive_from_core(d, line, "<test>");
            let m = dir_meta(&w);
            assert_eq!(m.filename, "<test>");
            assert_eq!(m.lineno, line);
            assert_eq!(m.hash, ffi::compute_directive_hash(d));
            assert!(!m.hash.is_empty());
            // User entries are key-sorted (deterministic, unlike the source map).
            let keys: Vec<&String> = m.user.iter().map(|(k, _)| k).collect();
            let mut sorted = keys.clone();
            sorted.sort();
            assert_eq!(keys, sorted, "meta user entries must be key-sorted");
        }
    }

    /// THE FIDELITY FIX: a numeric metadatum is now `meta-value::number` (typed),
    /// while a string metadatum stays `meta-value::text`. The old
    /// `directive(directive_to_json(..))` path gave `text` for BOTH.
    #[test]
    fn number_metadata_survives_the_component_input_bridge() {
        for s in [
            "42",
            "(1 / 3)",
            "123456789012345678901234567890.00000000001",
        ] {
            let input = super::json_from_meta_value(&wit::MetaValue::Number(s.into()));
            assert_eq!(
                rustledger_core::json_to_meta_value(&input),
                rustledger_core::MetaValue::Number(s.parse().unwrap())
            );
            let text = super::json_from_meta_value(&wit::MetaValue::Text(s.into()));
            assert_eq!(
                rustledger_core::json_to_meta_value(&text),
                rustledger_core::MetaValue::String(s.into())
            );
        }
    }

    #[test]
    fn numeric_metadata_is_typed_number_string_is_text() {
        let (dirs, lines) = load();
        let txn = dirs
            .iter()
            .zip(&lines)
            .find_map(|(d, &l)| match directive_from_core(d, l, "<test>") {
                wit::Directive::Transaction(t) => Some(t),
                _ => None,
            })
            .expect("transaction present");

        match user_get(&txn.meta, "num") {
            wit::MetaValue::Number(s) => assert_eq!(s, "42.50"),
            _ => panic!(
                "numeric metadata must be typed meta-value::number (the old DTO \
                 path collapsed it to text)"
            ),
        }
        match user_get(&txn.meta, "note") {
            wit::MetaValue::Text(s) => assert_eq!(s, "hello"),
            _ => panic!("string metadata must be meta-value::text"),
        }
    }

    /// Full field check of the transaction + its cost/price posting.
    #[test]
    fn transaction_fields_and_posting_cost_price() {
        let (dirs, lines) = load();
        let txn = dirs
            .iter()
            .zip(&lines)
            .find_map(|(d, &l)| match directive_from_core(d, l, "<test>") {
                wit::Directive::Transaction(t) => Some(t),
                _ => None,
            })
            .expect("transaction present");

        assert_eq!(txn.date, "2024-01-15");
        assert_eq!(txn.flag, "*");
        assert_eq!(txn.payee.as_deref(), Some("Broker"));
        assert_eq!(txn.narration.as_deref(), Some("Buy shares"));
        assert_eq!(txn.tags, vec!["trip".to_string()]);
        assert_eq!(txn.links, vec!["inv-1".to_string()]);
        assert_eq!(txn.postings.len(), 2);

        let stock = &txn.postings[0];
        assert_eq!(stock.account, "Assets:Stock");
        let units = stock.units.as_ref().expect("units");
        assert_eq!(units.number, "10");
        assert_eq!(units.currency, "AAPL");
        let cost = stock.cost.as_ref().expect("cost");
        match &cost.number {
            Some(wit::CostNumber::PerUnit(v)) => assert_eq!(v, "150.00"),
            _ => panic!("expected per-unit cost number"),
        }
        assert_eq!(cost.currency.as_deref(), Some("USD"));
        let price = stock.price.as_ref().expect("price");
        assert_eq!(price.number, "155.00");
        assert_eq!(price.currency, "USD");

        let cash = &txn.postings[1];
        assert_eq!(cash.account, "Assets:Cash");
        let cu = cash.units.as_ref().expect("units");
        assert_eq!(cu.number, "-1500.00");
        assert_eq!(cu.currency, "USD");
        assert!(cash.cost.is_none());
        assert!(cash.price.is_none());
    }

    /// A note's tags (its own and a `pushtag` block's) and links leave
    /// through `note-dir` and come back through `input-note` and through a
    /// loaded directive passed back in (#2573: all three dropped them).
    #[test]
    fn note_tags_and_links_round_trip() {
        let loaded = ffi::helpers::load_source(
            "2024-01-01 open Assets:Cash\n\
             pushtag #pushed\n\
             2024-03-05 note Assets:Cash \"called\" #ntag ^nlink\n\
             poptag #pushed\n",
        );
        assert!(loaded.errors.is_empty());
        let wit_note = loaded
            .directives
            .iter()
            .map(|d| directive_from_core(d, 1, "<test>"))
            .find(|w| matches!(w, wit::Directive::Note(_)))
            .expect("note");
        let wit::Directive::Note(n) = &wit_note else {
            unreachable!()
        };
        assert_eq!(n.tags, ["ntag", "pushed"]);
        assert_eq!(n.links, ["nlink"]);

        let note_tags = |d: Directive| match d {
            Directive::Note(n) => (
                n.tags.iter().map(ToString::to_string).collect::<Vec<_>>(),
                n.links.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ),
            other => panic!("expected a note, got {other:?}"),
        };
        let back = ffi::input_entry_to_directive(&super::loaded_directive_to_input(&wit_note))
            .expect("converts");
        assert_eq!(
            note_tags(back),
            (vec!["ntag".into(), "pushed".into()], vec!["nlink".into()])
        );
        let input = wit::InputDirective::Note(wit::InputNote {
            date: "2024-03-05".into(),
            account: "Assets:Cash".into(),
            comment: "called".into(),
            tags: vec!["b".into(), "a".into()],
            links: vec!["l".into()],
            meta: vec![],
        });
        let back = ffi::input_entry_to_directive(&super::input_entry(&input)).expect("converts");
        assert_eq!(
            note_tags(back),
            (vec!["a".into(), "b".into()], vec!["l".into()])
        );
    }

    /// Spot-check the remaining directive shapes (balance/price/commodity/
    /// document/custom/close), including typed `custom` arguments.
    #[test]
    fn other_directive_shapes() {
        let (dirs, lines) = load();
        let wits: Vec<wit::Directive> = dirs
            .iter()
            .zip(&lines)
            .map(|(d, &l)| directive_from_core(d, l, "<test>"))
            .collect();

        // balance: amount + tolerance None (none was written).
        let bal = wits
            .iter()
            .find_map(|w| match w {
                wit::Directive::Balance(b) => Some(b),
                _ => None,
            })
            .expect("balance");
        assert_eq!(bal.account, "Assets:Cash");
        assert_eq!(bal.amount.number, "-1500.00");
        assert_eq!(bal.amount.currency, "USD");
        assert!(bal.tolerance.is_none());

        // price.
        let price = wits
            .iter()
            .find_map(|w| match w {
                wit::Directive::Price(p) => Some(p),
                _ => None,
            })
            .expect("price");
        assert_eq!(price.currency, "AAPL");
        assert_eq!(price.amount.number, "160.00");
        assert_eq!(price.amount.currency, "USD");

        // commodity: string meta stays text.
        let com = wits
            .iter()
            .find_map(|w| match w {
                wit::Directive::Commodity(c) => Some(c),
                _ => None,
            })
            .expect("commodity");
        assert_eq!(com.currency, "AAPL");
        match user_get(&com.meta, "name") {
            wit::MetaValue::Text(s) => assert_eq!(s, "Apple Inc"),
            _ => panic!("commodity name meta must be text"),
        }

        // document: tags + links carried.
        let doc = wits
            .iter()
            .find_map(|w| match w {
                wit::Directive::Document(d) => Some(d),
                _ => None,
            })
            .expect("document");
        assert_eq!(doc.path, "/docs/x.pdf");
        assert_eq!(doc.tags, vec!["dtag".to_string()]);
        assert_eq!(doc.links, vec!["dlink".to_string()]);

        // custom: typed values carry their value-type tag; numeric arg is number.
        let custom = wits
            .iter()
            .find_map(|w| match w {
                wit::Directive::Custom(c) => Some(c),
                _ => None,
            })
            .expect("custom");
        assert_eq!(custom.custom_type, "budget");
        assert_eq!(custom.values.len(), 2);
        assert_eq!(custom.values[0].value_type, "string");
        match &custom.values[0].value {
            wit::MetaValue::Text(s) => assert_eq!(s, "groceries"),
            _ => panic!("custom string arg must be text"),
        }
        assert_eq!(custom.values[1].value_type, "number");
        match &custom.values[1].value {
            wit::MetaValue::Number(s) => assert_eq!(s, "500.00"),
            _ => panic!("custom numeric arg must be number"),
        }

        // close.
        let close = wits
            .iter()
            .find_map(|w| match w {
                wit::Directive::Close(c) => Some(c),
                _ => None,
            })
            .expect("close");
        assert_eq!(close.account, "Assets:Cash");
    }

    /// WIT `cost-number` mapping, both directions — the fifth `CostNumber`
    /// wire mirror. The four JSON mirrors are held to one canonical shape
    /// by `rustledger-wasm/tests/cost_number_wire_parity.rs` (W1); the WIT
    /// variant is positional rather than `kind`-tagged, so what parity
    /// means HERE is: every core variant lowers to the same-named WIT arm
    /// with the same string payloads (scale preserved), and every WIT arm
    /// raises into the matching `InputCostNumber` variant. A new
    /// `CostNumber` variant makes both matches non-exhaustive, forcing an
    /// update at exactly these two sites.
    #[test]
    fn cost_number_lowers_to_matching_wit_arms() {
        let d = |s: &str| rustledger_core::Number::from_str_exact(s).unwrap();
        match cost_number_from_core(rustledger_core::CostNumber::PerUnit { value: d("100") }) {
            wit::CostNumber::PerUnit(v) => assert_eq!(v, "100"),
            other => panic!("PerUnit lowered to wrong arm: {other:?}"),
        }
        match cost_number_from_core(rustledger_core::CostNumber::Total { value: d("1500") }) {
            wit::CostNumber::Total(v) => assert_eq!(v, "1500"),
            other => panic!("Total lowered to wrong arm: {other:?}"),
        }
        match cost_number_from_core(rustledger_core::CostNumber::Compound {
            per_unit: d("5.00"),
            total: d("10.00"),
        }) {
            wit::CostNumber::Compound((per_unit, total)) => {
                assert_eq!(per_unit, "5.00", "scale must be preserved");
                assert_eq!(total, "10.00");
            }
            other => panic!("Compound lowered to wrong arm: {other:?}"),
        }
        match cost_number_from_core(rustledger_core::CostNumber::PerUnitFromTotal(
            rustledger_core::BookedCost {
                per_unit: d("150"),
                total: d("300"),
            },
        )) {
            wit::CostNumber::PerUnitFromTotal((per_unit, total)) => {
                assert_eq!(per_unit, "150");
                assert_eq!(total, "300");
            }
            other => panic!("PerUnitFromTotal lowered to wrong arm: {other:?}"),
        }
    }

    /// An inventory cell lists the positions `rledger query` prints for it
    /// (#3261): a lot sold down to zero is left out, and the rest come in
    /// display order (currency, then quantity, largest first), each with its
    /// cost. It listed every raw lot, the emptied one included, in the order
    /// they were acquired.
    #[test]
    fn inventory_cell_lists_the_positions_the_cli_prints_3261() {
        use rustledger_core::{Amount, Cost, Inventory, Number, Position};
        let lot = |units: i64, cost: i64| {
            Position::with_cost(
                Amount::new(Number::from(units), "X"),
                Cost::new(Number::from(cost), "USD"),
            )
        };
        let mut inv = Inventory::new();
        inv.add(lot(1, 90));
        inv.add(lot(2, 100));
        inv.add(lot(5, 120));
        inv.add(lot(-2, 100));
        let value = rustledger_query::Value::Inventory(std::sync::Arc::new(inv));

        let wit::QueryValue::Inventory(positions) = super::query_value(&value) else {
            panic!("an inventory lowers to `inventory`");
        };
        let got: Vec<(String, Option<String>)> = positions
            .iter()
            .map(|p| {
                let cost = p.cost.as_ref().and_then(|c| match &c.number {
                    Some(wit::CostNumber::PerUnit(n)) => Some(n.clone()),
                    _ => None,
                });
                (p.units.number.clone(), cost)
            })
            .collect();
        assert_eq!(
            got,
            [
                ("5".to_string(), Some("120".to_string())),
                ("1".to_string(), Some("90".to_string())),
            ]
        );
    }

    #[test]
    fn wit_cost_number_raises_to_matching_input_variants() {
        let cases = [
            wit::CostNumber::PerUnit("100".to_string()),
            wit::CostNumber::Total("1500".to_string()),
            wit::CostNumber::Compound(("5.00".to_string(), "10.00".to_string())),
            wit::CostNumber::PerUnitFromTotal(("150".to_string(), "300".to_string())),
        ];
        for case in &cases {
            match (case, input_cost_number(case)) {
                (wit::CostNumber::PerUnit(v), ffi::InputCostNumber::PerUnit { value }) => {
                    assert_eq!(&value, v);
                }
                (wit::CostNumber::Total(v), ffi::InputCostNumber::Total { value }) => {
                    assert_eq!(&value, v);
                }
                (
                    wit::CostNumber::Compound((p, t)),
                    ffi::InputCostNumber::Compound { per_unit, total },
                ) => {
                    assert_eq!(&per_unit, p);
                    assert_eq!(&total, t);
                }
                (
                    wit::CostNumber::PerUnitFromTotal((p, t)),
                    ffi::InputCostNumber::PerUnitFromTotal { per_unit, total },
                ) => {
                    assert_eq!(&per_unit, p);
                    assert_eq!(&total, t);
                }
                (case, got) => panic!("WIT {case:?} raised to wrong variant: {got:?}"),
            }
        }
    }

    /// WIT 3.4.0 `session.from-entries`: a held directive set answers
    /// queries with no per-call marshaling, and conversion-failing
    /// directives (un-lexable accounts) are dropped like
    /// `builder.query-entries` — observable via `info()`.
    #[test]
    fn session_from_entries_holds_and_queries() {
        use super::SessionState;
        // Round-trip the comprehensive LEDGER through the real load path
        // (parse + book) into WIT directives, then hold them in a session
        // built from that WIT list.
        let loaded = ffi::helpers::load_source(LEDGER);
        let wit_dirs: Vec<wit::Directive> = loaded
            .directives
            .iter()
            .map(|d| directive_from_core(d, 0, "<test>"))
            .collect();
        let n = wit_dirs.len();
        let session = SessionState::from_entries(&wit_dirs);
        assert_eq!(
            session.info().entries.len(),
            n,
            "all well-formed directives must survive the hold"
        );
        let result = session.query("SELECT account, sum(position) GROUP BY account");
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(!result.rows.is_empty());

        // An un-lexable account drops its directive (mirrors query-entries).
        let bad = directive_from_core(
            &rustledger_core::Directive::Open(rustledger_core::Open::new(
                rustledger_core::naive_date(2024, 1, 1).unwrap(),
                "bad account name",
            )),
            0,
            "<test>",
        );
        let session = SessionState::from_entries(&[bad]);
        assert_eq!(session.info().entries.len(), 0);
    }
}

// ---- importer interface (3.5.0) ------------------------------------------
//
// The `rledger extract` engine over the component boundary (roadmap "import
// over the component boundary"). Content arrives as bytes from the host —
// there is no file to read — so extraction goes through the importer crate's
// content-based entry points (`CsvImporter::extract_string`,
// `OfxImporter::extract_from_string`). The declarative config is ONE
// `importers.toml` entry parsed by the canonical
// `rustledger_importer::toml_entry` schema module shared with the CLI.

use crate::exports::rustledger::ledger::importer as imp;
use rustledger_importer::csv_importer::CsvImporter;
use rustledger_importer::{DetectedFormat, OfxImporter, detect_format, toml_entry};

/// Names of built-in importers that recognize the file. Delegates to the
/// canonical `rustledger_importer::detect_format` — the extension is
/// authoritative when recognized; the content sniff only decides for
/// absent/unrecognized extensions (misnamed downloads).
pub fn import_identify(filename: &str, content: &[u8]) -> Vec<String> {
    match detect_format(filename, content) {
        Some(DetectedFormat::Ofx) => vec!["OFX/QFX".to_string()],
        Some(DetectedFormat::Csv) => vec!["CSV".to_string()],
        None => Vec::new(),
    }
}

/// Infer a CSV mapping; returns an `importers.toml` entry (bare TOML table)
/// that round-trips into [`import_extract`].
pub fn import_infer(_filename: &str, content: &[u8]) -> Result<String, String> {
    let text = std::str::from_utf8(content).map_err(|_| "content is not UTF-8".to_string())?;
    let inferred = rustledger_importer::csv_inference::infer_csv_config(text)
        .ok_or_else(|| "content does not look like parseable CSV".to_string())?;
    toml_entry::entry_toml_from_inferred("inferred", &inferred).map_err(|e| e.to_string())
}

/// Extract directives from statement bytes using a declarative config entry.
///
/// Mirrors the CLI's semantics: `currency` defaults to USD when the entry
/// omits it (the schema's documented default — the CLI applies the same
/// default when neither `--currency` nor the entry names one), and
/// non-UTF-8 content is decoded lossily so
/// a Latin-1 OFX 1.x download degrades to replacement characters in text
/// fields instead of dead-ending a file `identify` just recognized.
pub fn import_extract(
    filename: &str,
    content: &[u8],
    config: &str,
) -> Result<imp::ExtractResult, String> {
    let mut entry = toml_entry::ImporterEntry::from_toml_str(config).map_err(|e| e.to_string())?;
    if entry.preprocess.is_some() {
        return Err(
            "`preprocess` is not available over the component boundary (a WASI \
             component cannot exec): run the preprocessor on the host and pass \
             its output as `content`"
                .to_string(),
        );
    }
    if entry.currency.is_none() {
        entry.currency = Some("USD".to_string());
    }
    // The entry's `[importers.payees]` (#2550), validated before extracting.
    // One entry is all this surface receives, so there is no shared table.
    let payee_rules = entry.payee_rules(None).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(content);

    let mut result = if detect_format(filename, content) == Some(DetectedFormat::Ofx) {
        // OFX needs only account/currency; column mappings don't apply.
        // `account` is required HERE (not defaulted): the builder would
        // otherwise silently target Expenses:Unknown, which is wrong for
        // the asset/liability account a statement belongs to.
        let Some(ref account) = entry.account else {
            return Err("OFX extraction requires `account` in the config entry".to_string());
        };
        let mut builder = rustledger_importer::ImporterConfig::csv().account(account);
        if let Some(ref currency) = entry.currency {
            builder = builder.currency(currency);
        }
        let cfg = builder.build().map_err(|e| e.to_string())?;
        OfxImporter
            .extract_from_string(&text, &cfg)
            .map_err(|e| e.to_string())?
    } else {
        let cfg = toml_entry::build_config_from_entry(&entry).map_err(|e| e.to_string())?;
        CsvImporter
            .extract_string(&text, &cfg)
            .map_err(|e| e.to_string())?
    };

    // After the importer, whose account mappings matched the raw text, as
    // the CLI does.
    payee_rules.apply(&mut result.directives);

    Ok(imp::ExtractResult {
        entries: result
            .directives
            .iter()
            .map(|d| directive_from_core(d, 0, filename))
            .collect(),
        warnings: result.warnings.into_iter().map(extract_warning).collect(),
    })
}

/// An import warning as the structured `error` record (severity `warning`,
/// phase `extract`) — same diagnostic shape as every other surface, and
/// line/field attribution can be added later without a record-shape break.
fn extract_warning(message: String) -> wit::Error {
    wit::Error {
        message,
        code: None,
        filename: None,
        line: None,
        column: None,
        field: None,
        entry_index: None,
        severity: "warning".to_string(),
        phase: "extract".to_string(),
    }
}

#[cfg(test)]
mod session_options_tests {
    //! The `from-entries-with-options` carrier (WIT 3.7.0, #1766): a
    //! session rebuilt from another session's `info()` must classify
    //! accounts with the LEDGER's roots, where the options-less
    //! `from_entries` falls back to the defaults. POSSIGN is the exact
    //! observable the L5 note recorded as broken.

    use super::SessionState;

    const RENAMED: &str = "\
option \"name_income\" \"Einnahmen\"
2024-01-01 open Einnahmen:Salary
2024-01-01 open Assets:Bank

2024-01-02 * \"pay\"
  Assets:Bank  100.00 USD
  Einnahmen:Salary
";

    /// The first cell of the first row as the typed numeric value —
    /// exact-variant matching, not a debug-substring proxy (Copilot
    /// review: `contains("-100")` also matches "-1000").
    fn first_number(result: &super::out::QueryResult) -> String {
        match result
            .rows
            .first()
            .and_then(|r| r.first())
            .expect("query returns at least one row")
        {
            super::wit::QueryValue::Number(n) => n.clone(),
            other => panic!("POSSIGN must return query-value::number, got {other:?}"),
        }
    }

    #[test]
    fn with_options_honors_renamed_roots_where_from_entries_defaults() {
        let loaded = SessionState::from_source(RENAMED);
        let info = loaded.info();
        assert!(
            info.errors.is_empty(),
            "fixture must load: {:?}",
            info.errors
        );

        // POSSIGN negates income-rooted accounts; "Einnahmen" is income
        // only when the ledger's renamed roots are carried.
        let query = "SELECT possign(100, 'Einnahmen:Salary')";

        let with_options =
            SessionState::from_entries_with_options(&info.entries, info.options.clone());
        assert_eq!(
            first_number(&with_options.query(query)),
            "-100",
            "renamed income root must POSSIGN-negate"
        );

        let without_options = SessionState::from_entries(&info.entries);
        assert_eq!(
            first_number(&without_options.query(query)),
            "100",
            "options-less entries default the classifier (documented, #1766)"
        );
    }

    /// Empty `name-*` roots are replaced with defaults — a
    /// zero-initialized options record must not silently break every
    /// classification (deep review of #1805).
    #[test]
    fn empty_roots_fall_back_to_defaults() {
        let loaded = SessionState::from_source(RENAMED);
        let info = loaded.info();
        let mut options = info.options.clone();
        options.name_assets = String::new();
        let session = SessionState::from_entries_with_options(&info.entries, options);
        let echoed = session.info().options;
        assert_eq!(echoed.name_assets, "Assets", "empty root falls back");
        assert_eq!(
            echoed.name_income, "Einnahmen",
            "provided roots pass through"
        );
    }

    /// `info()` echoes the provided options — the session is the
    /// canonical carrier, so a host can round-trip them.
    #[test]
    fn info_echoes_provided_options() {
        let loaded = SessionState::from_source(RENAMED);
        let info = loaded.info();
        let session = SessionState::from_entries_with_options(&info.entries, info.options.clone());
        assert_eq!(session.info().options.name_income, "Einnahmen");
        // And the options-less constructor documents its default.
        assert_eq!(
            SessionState::from_entries(&info.entries)
                .info()
                .options
                .name_income,
            "Income"
        );
    }

    /// #1806: `session.clamp` drives classification and the synthesized
    /// summary account names from the HELD options. A ledger renaming its
    /// income root and its `account_previous_earnings` must roll pre-window
    /// income into the configured account — where the options-less
    /// `from_entries` path falls back to beancount defaults.
    #[test]
    fn clamp_honors_held_options_for_classification_and_summaries() {
        const RENAMED_EARNINGS: &str = "\
option \"name_income\" \"Einnahmen\"
option \"name_equity\" \"Eigenkapital\"
option \"account_previous_earnings\" \"Gewinn\"
option \"account_previous_balances\" \"Anfang\"
2023-01-01 open Assets:Bank
2023-01-01 open Einnahmen:Lohn

2023-06-01 * \"pre-window pay\"
  Assets:Bank  100.00 EUR
  Einnahmen:Lohn  -100.00 EUR
";
        let loaded = SessionState::from_source(RENAMED_EARNINGS);
        let info = loaded.info();
        assert!(
            info.errors.is_empty(),
            "fixture must load: {:?}",
            info.errors
        );

        let mentions = |dirs: &[super::wit::Directive], account: &str| {
            dirs.iter().any(|d| {
                matches!(d, super::wit::Directive::Transaction(t)
                    if t.postings.iter().any(|p| p.account == account))
            })
        };

        // Held options: pre-window income (a RENAMED root) rolls up, and
        // the summary legs use the configured equity accounts.
        let held = SessionState::from_entries_with_options(&info.entries, info.options.clone());
        let clamped = held.clamp("2024-01-01", "2024-12-31").unwrap();
        assert!(
            mentions(&clamped, "Eigenkapital:Gewinn"),
            "renamed income must roll into the configured earnings account"
        );
        assert!(
            mentions(&clamped, "Eigenkapital:Anfang"),
            "opening balance must use the configured contra account"
        );
        assert!(
            !mentions(&clamped, "Equity:Opening-Balances")
                && !mentions(&clamped, "Equity:Earnings:Previous"),
            "no hardcoded default summary accounts on a renamed ledger"
        );

        // Options-less path: same entries, but classification falls back to
        // defaults, so the renamed `Einnahmen` root is NOT income and no
        // earnings rollup is synthesized.
        let defaulted = SessionState::from_entries(&info.entries);
        let clamped = defaulted.clamp("2024-01-01", "2024-12-31").unwrap();
        assert!(
            !mentions(&clamped, "Eigenkapital:Gewinn")
                && !mentions(&clamped, "Equity:Earnings:Previous"),
            "default classifier does not treat Einnahmen as income, so no earnings summary"
        );
    }
}

#[cfg(test)]
mod session_format_tests {
    //! `session.format` (WIT 3.8.0, #1766): render the held entries
    //! honoring the ledger's display precision. The distinguishing
    //! observable: an option precision WIDER than every written amount —
    //! inference alone can never produce it, so padding to it proves the
    //! held options reached the renderer.

    use super::SessionState;

    /// `USD:0.001` (3dp) is wider than the written 2dp, so the padded
    /// third decimal can only come from the option.
    const PRECISION_LEDGER: &str = "\
option \"display_precision\" \"USD:0.001\"
2024-01-01 open Assets:Bank
2024-01-01 open Equity:Start
2024-01-02 * \"deposit\"
  Assets:Bank 100.50 USD
  Equity:Start
2024-01-15 balance Assets:Bank  100.50 USD
";

    #[test]
    fn format_pads_to_display_precision_option() {
        let session = SessionState::from_source(PRECISION_LEDGER);
        let info = session.info();
        assert!(
            info.errors.is_empty(),
            "fixture must load: {:?}",
            info.errors
        );
        let text = session.format().expect("held entries render");
        assert!(
            text.contains("2024-01-15 balance Assets:Bank 100.500 USD\n"),
            "option 3dp must pad the written 2dp amount, got:\n{text}"
        );
    }

    #[test]
    fn held_options_cannot_relax_exact_padding() {
        let loaded = SessionState::from_source(
            "2024-01-01 open Assets:A\n2024-01-01 open Equity:O\n\
             2024-01-02 * \"x\"\n  Assets:A  99.97 USD\n  Equity:O  -99.97 USD\n\
             2024-01-03 pad Assets:A Equity:O\n2024-01-10 balance Assets:A 100.00 USD\n",
        );
        let info = loaded.info();
        let padding = |state: &SessionState| {
            let result =
                state.query("SELECT sum(number) WHERE flag = 'P' AND account = 'Assets:A'");
            format!("{:?}", result.rows)
        };
        let state = SessionState::from_entries_with_options(&info.entries, info.options);
        assert!(state.errors.is_empty(), "{:?}", state.errors);
        assert!(padding(&state).contains("0.03"));
        let print = format!("{:?}", state.query("PRINT").rows);
        assert!(
            !print.contains("display_precision"),
            "inferred precision became explicit: {print}"
        );
    }

    /// The round-trip that motivated the whole options carrier: a session
    /// rebuilt from another session's `info()` formats identically WITH
    /// the options, and falls back to entry-inferred precision without.
    #[test]
    fn from_entries_with_options_carries_display_precision() {
        let loaded = SessionState::from_source(PRECISION_LEDGER);
        let info = loaded.info();
        assert!(
            info.options
                .display_precision
                .contains(&("USD".to_string(), 3)),
            "loader must derive 3 digits from USD:0.001, got {:?}",
            info.options.display_precision
        );

        let with_options =
            SessionState::from_entries_with_options(&info.entries, info.options.clone());
        let text = with_options.format().expect("held entries render");
        assert!(
            text.contains("2024-01-15 balance Assets:Bank 100.500 USD\n"),
            "held options must pad to 3dp, got:\n{text}"
        );

        let without_options = SessionState::from_entries(&info.entries);
        let text = without_options.format().expect("held entries render");
        assert!(
            text.contains("2024-01-15 balance Assets:Bank 100.50 USD\n"),
            "options-less entries keep the entry-inferred 2dp, got:\n{text}"
        );
    }

    /// #2911: a host-supplied `booking-method` the loader would reject (a
    /// lowercase `fifo`) is reported as a session error and replaced by the
    /// default, so it cannot silently change what the session realizes with;
    /// a valid or empty one is not an error, and `info()` echoes the method
    /// used.
    #[test]
    fn test_from_entries_with_options_reports_an_invalid_booking_method() {
        let info = SessionState::from_source(PRECISION_LEDGER).info();
        let with = |method: &str| {
            let mut options = info.options.clone();
            options.booking_method = method.to_string();
            SessionState::from_entries_with_options(&info.entries, options)
        };

        let valid = with("FIFO");
        assert!(valid.errors.is_empty(), "{:?}", valid.errors);
        assert_eq!(valid.info().options.booking_method, "FIFO");

        let empty = with("");
        assert!(empty.errors.is_empty(), "{:?}", empty.errors);
        assert_eq!(empty.info().options.booking_method, "STRICT");

        // Lowercase, or a space on either side: each is what the loader
        // rejects (as beancount does), quoted exactly as the host sent it.
        for sent in ["fifo", "FIFO ", " FIFO"] {
            let rejected = with(sent);
            assert_eq!(rejected.errors.len(), 1, "{sent:?}: {:?}", rejected.errors);
            assert!(
                rejected.errors[0]
                    .message
                    .contains(&format!("invalid booking_method {sent:?}")),
                "{sent:?}: {:?}",
                rejected.errors
            );
            assert_eq!(
                rejected.errors[0].code.as_deref(),
                Some("E7002"),
                "{sent:?}: {:?}",
                rejected.errors
            );
            assert_eq!(rejected.info().options.booking_method, "STRICT", "{sent:?}");
        }
    }

    /// #2911, #2929: a session from a file whose `booking_method` was
    /// rejected still runs the host's session plugins, lists the option's
    /// E7002 among its errors (`info()`) and not the refusal as well, and its
    /// queries refuse, listing the refusal in the E7002's place
    /// (`Ledger::query_option_errors`).
    #[test]
    fn test_from_file_invalid_booking_method_refuses_queries_only() {
        const E7002: &str = "Invalid value \"fifo\" for option \"booking_method\"";
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.beancount");
        std::fs::write(
            &path,
            "option \"booking_method\" \"fifo\"\n\
             2024-01-01 open Assets:Cash\n2024-01-01 open Income:Salary\n\
             2024-01-02 * \"pay\"\n  Assets:Cash  100 USD\n  Income:Salary\n",
        )
        .expect("write");
        let session = SessionState::from_file(
            path.to_str().expect("utf-8"),
            true,
            &["check_commodity".to_string()],
        );
        // The session plugin ran (its finding is listed), which it would not
        // over a load error, and the refusal is not among the errors.
        assert!(
            session
                .errors
                .iter()
                .any(|e| e.message.contains("Missing Commodity")),
            "the session plugin must run: {:?}",
            session.errors
        );
        let listed = |errors: &[super::wit::Error]| {
            (
                errors
                    .iter()
                    .filter(|e| e.message.starts_with(E7002))
                    .count(),
                errors
                    .iter()
                    .filter(|e| e.message.contains("is not a booking method"))
                    .count(),
            )
        };
        assert_eq!(
            listed(&session.info().errors),
            (1, 0),
            "the E7002, not the refusal: {:?}",
            session.errors
        );
        let result = session.query("SELECT narration");
        assert!(result.columns.is_empty(), "{result:?}");
        assert_eq!(listed(&result.errors), (0, 1), "{result:?}");
    }

    /// Commodity `precision:` metadata travels IN the held entries (it is
    /// a directive, not an option), so even the options-less path honors
    /// it — and it wins over the option, same precedence as the loader
    /// (pinned currency-by-currency in
    /// `rustledger_core::display_context`'s precedence test).
    #[test]
    fn commodity_precision_metadata_survives_the_entries_round_trip() {
        const LEDGER: &str = "\
option \"display_precision\" \"USD:0.1\"
2024-01-01 commodity USD
  precision: 4
2024-01-01 open Assets:Bank
2024-01-01 open Equity:Start
2024-01-02 * \"deposit\"
  Assets:Bank 100.50 USD
  Equity:Start
2024-01-15 balance Assets:Bank  100.50 USD
";
        let loaded = SessionState::from_source(LEDGER);
        let info = loaded.info();
        assert!(
            info.errors.is_empty(),
            "fixture must load: {:?}",
            info.errors
        );
        for session in [
            &loaded,
            &SessionState::from_entries_with_options(&info.entries, info.options.clone()),
            &SessionState::from_entries(&info.entries),
        ] {
            let text = session.format().expect("held entries render");
            assert!(
                text.contains("2024-01-15 balance Assets:Bank 100.5000 USD\n"),
                "commodity metadata 4dp must win everywhere, got:\n{text}"
            );
        }
    }
}

#[cfg(test)]
mod importer_tests {
    use super::*;

    const CSV: &str =
        "Date,Description,Amount\n2026-07-01,Coffee Shop,-4.50\n2026-07-02,Salary,2500.00\n";
    const OFX: &str = "OFXHEADER:100\nDATA:OFXSGML\n\n<OFX><BANKMSGSRSV1><STMTTRNRS><STMTRS>\n<CURDEF>USD\n<BANKTRANLIST>\n<STMTTRN><TRNTYPE>DEBIT<DTPOSTED>20260701<TRNAMT>-4.50<FITID>1<NAME>Coffee</STMTTRN>\n</BANKTRANLIST></STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>\n";

    #[test]
    fn identify_by_extension_and_sniff() {
        assert_eq!(import_identify("bank.csv", CSV.as_bytes()), vec!["CSV"]);
        assert_eq!(import_identify("bank.qfx", OFX.as_bytes()), vec!["OFX/QFX"]);
        // Misnamed OFX download: content sniff catches it.
        assert_eq!(
            import_identify("statement.txt", OFX.as_bytes()),
            vec!["OFX/QFX"]
        );
        // Headerless junk matches nothing.
        assert!(import_identify("blob.bin", &[0u8, 159, 146, 150]).is_empty());
    }

    /// The extract -> dedup -> format-loaded loop a host review UI runs.
    #[test]
    fn dedup_flags_and_format_loaded_close_the_loop() {
        let config = "name = \"x\"\naccount = \"Assets:Bank\"\ndate_column = \"Date\"\nnarration_column = \"Description\"\namount_column = \"Amount\"\n";
        let first = import_extract("bank.csv", CSV.as_bytes(), config).expect("extracts");
        assert_eq!(first.entries.len(), 2);

        // Re-importing the same statement into a session holding it:
        // every entry is a duplicate; an empty session flags nothing.
        let book = |entries: &[wit::Directive]| {
            SessionState::from_source(&format_loaded(entries, false).unwrap())
        };
        let held = book(&first.entries);
        assert_eq!(held.dedup(&first.entries).unwrap(), vec![true, true]);
        let empty = SessionState::from_entries(&[]);
        assert_eq!(empty.dedup(&first.entries).unwrap(), vec![false, false]);

        // A fuzzy near-miss agrees with the canonical matcher: same
        // date/amount, lightly-reworded narration is still a duplicate.
        let mut reworded = first.entries.clone();
        if let wit::Directive::Transaction(t) = &mut reworded[0] {
            t.narration = Some("Coffee Shop purchase".to_string());
        }
        assert_eq!(held.dedup(&reworded).unwrap(), vec![true, true]);

        // The WIT contract for `session.dedup` (3.13.0), claim by claim.
        // Held transactions are a multiset: two identical candidates against
        // one held entry flag only the first.
        let one = book(&first.entries[..1]);
        let twice = vec![first.entries[0].clone(), first.entries[0].clone()];
        assert_eq!(one.dedup(&twice).unwrap(), vec![true, false]);
        // Another first-posting commodity is a different transaction.
        let mut other_ccy = first.entries[..1].to_vec();
        if let wit::Directive::Transaction(t) = &mut other_ccy[0]
            && let Some(units) = t.postings[0].units.as_mut()
        {
            units.currency = "XYZ".to_string();
        }
        assert_eq!(one.dedup(&other_ccy).unwrap(), vec![false]);
        // A shared `^ofx-`/`^csv-` id link with the same first-posting money
        // flags a candidate whatever its text says.
        let mut linked = first.entries[..1].to_vec();
        if let wit::Directive::Transaction(t) = &mut linked[0] {
            t.links.push("csv-tx1".to_string());
        }
        let held_linked = book(&linked);
        let mut renamed = linked.clone();
        if let wit::Directive::Transaction(t) = &mut renamed[0] {
            t.narration = Some("Completely different text".to_string());
        }
        assert_eq!(held_linked.dedup(&renamed).unwrap(), vec![true]);

        // The extracted entries render to canonical text a host can write
        // into the ledger file.
        let text = format_loaded(&first.entries, false).expect("renders");
        assert!(text.contains("Assets:Bank"), "{text}");
        assert!(text.contains("2026-07-01"), "{text}");
    }

    /// The extension is authoritative: a CSV whose narration mentions
    /// "<OFX" must stay on the CSV path (review finding — the sniff must
    /// not override an explicit extension).
    #[test]
    fn csv_extension_beats_ofx_looking_content() {
        let csv = "Date,Description,Amount\n2026-07-01,REFUND <OFX PORTAL>,-4.50\n";
        assert_eq!(import_identify("bank.csv", csv.as_bytes()), vec!["CSV"]);
        let config = "name = \"x\"\naccount = \"Assets:Bank\"\ndate_column = \"Date\"\nnarration_column = \"Description\"\namount_column = \"Amount\"\n";
        let result = import_extract("bank.csv", csv.as_bytes(), config).expect("CSV path");
        assert_eq!(result.entries.len(), 1);
    }

    /// Currency defaults to USD (the schema's documented default), so an
    /// entry with only account works over the component exactly like the
    /// CLI, where the --currency flag default supplies it.
    #[test]
    fn currency_defaults_to_usd() {
        let config = "name = \"ofx\"\naccount = \"Assets:Checking\"\n";
        let result = import_extract("bank.ofx", OFX.as_bytes(), config).expect("extracts");
        assert_eq!(result.entries.len(), 1);
    }

    /// Latin-1 OFX (CHARSET:1252, the OFX 1.x default many banks emit) is
    /// decoded lossily instead of dead-ending a file identify recognized.
    #[test]
    fn latin1_ofx_extracts_lossily() {
        let mut bytes = OFX.replace("Coffee", "Entr~e").into_bytes();
        let idx = bytes.iter().position(|&b| b == b'~').expect("marker");
        bytes[idx] = 0xE9; // \u{e9} in Latin-1 (Entree with an accent) — invalid UTF-8
        assert_eq!(import_identify("bank.ofx", &bytes), vec!["OFX/QFX"]);
        let config = "name = \"ofx\"\naccount = \"Assets:Checking\"\ncurrency = \"USD\"\n";
        let result = import_extract("bank.ofx", &bytes, config).expect("lossy decode extracts");
        assert_eq!(result.entries.len(), 1);
    }

    /// The infer -> extract loop a GUI host runs: infer a mapping, append
    /// account/currency, extract with it.
    #[test]
    fn infer_round_trips_into_extract() {
        let config = import_infer("bank.csv", CSV.as_bytes()).expect("inferable");
        let config = format!("{config}account = \"Assets:Bank\"\ncurrency = \"USD\"\n");
        let result = import_extract("bank.csv", CSV.as_bytes(), &config).expect("extracts");
        assert_eq!(result.entries.len(), 2);
        let wit::Directive::Transaction(txn) = &result.entries[0] else {
            panic!("expected a transaction");
        };
        assert!(txn.postings.iter().any(|p| p.account == "Assets:Bank"));
        // Extracted entries carry the statement filename as provenance.
        assert_eq!(txn.meta.filename, "bank.csv");
    }

    #[test]
    fn extract_ofx_needs_only_account_and_currency() {
        let config = "name = \"ofx\"\naccount = \"Assets:Checking\"\ncurrency = \"USD\"\n";
        let result = import_extract("bank.ofx", OFX.as_bytes(), config).expect("extracts");
        assert_eq!(result.entries.len(), 1);
    }

    /// OFX without `account` is an error, not a silent import into the
    /// builder's Expenses:Unknown default (review comment).
    #[test]
    fn extract_ofx_without_account_is_rejected() {
        let err =
            import_extract("bank.ofx", OFX.as_bytes(), "name = \"ofx\"").expect_err("rejects");
        assert!(err.contains("account"), "{err}");
    }

    /// `preprocess` cannot exec inside a component — reject with guidance.
    #[test]
    fn extract_rejects_preprocess_entries() {
        let config = "name = \"pdf\"\naccount = \"Assets:Bank\"\npreprocess = [\"pdftotext\"]";
        let err = import_extract("x.csv", CSV.as_bytes(), config).expect_err("rejects");
        assert!(err.contains("host"), "{err}");
    }

    /// An entry's `[importers.payees]` (#2550) rewrites the payee over the
    /// component too, for CSV and OFX, leaving the narration as it was; a
    /// pattern that cannot compile is an error naming the entry.
    #[test]
    fn extract_applies_the_entry_payee_table() {
        let config = "name = \"x\"\naccount = \"Assets:Bank\"\ndate_column = \"Date\"\n\
            narration_column = \"Description\"\namount_column = \"Amount\"\n\
            [payees]\n\"/^coffee/\" = \"Cafe\"\n";
        let payees = |result: &imp::ExtractResult| -> Vec<(Option<String>, Option<String>)> {
            result
                .entries
                .iter()
                .filter_map(|d| match d {
                    wit::Directive::Transaction(t) => Some((t.payee.clone(), t.narration.clone())),
                    _ => None,
                })
                .collect()
        };
        let csv = import_extract("bank.csv", CSV.as_bytes(), config).expect("extracts");
        assert_eq!(
            payees(&csv)[0],
            (Some("Cafe".to_string()), Some("Coffee Shop".to_string()))
        );
        assert_eq!(payees(&csv)[1].0, None, "no rule matches Salary");

        let ofx_config =
            "name = \"o\"\naccount = \"Assets:Bank\"\n[payees]\n\"coffee\" = \"Cafe\"\n";
        let ofx = import_extract("bank.ofx", OFX.as_bytes(), ofx_config).expect("extracts");
        assert_eq!(payees(&ofx)[0].0.as_deref(), Some("Cafe"));

        let bad = "name = \"o\"\naccount = \"Assets:Bank\"\n[payees]\n\"/(/\" = \"Cafe\"\n";
        let err = import_extract("bank.ofx", OFX.as_bytes(), bad).expect_err("rejects");
        assert!(err.contains("importer 'o': [importers.payees]"), "{err}");
    }

    #[test]
    fn extract_rejects_malformed_config() {
        assert!(import_extract("bank.csv", CSV.as_bytes(), "not = [valid").is_err());
        // Missing `name` is a schema violation, same as the CLI.
        assert!(import_extract("bank.csv", CSV.as_bytes(), "account = \"Assets:Bank\"").is_err());
    }
}

/// `session.returns` (WIT 3.9.0, #1847): the returns engine over the boundary.
#[cfg(test)]
mod returns_tests {
    use super::SessionState;

    const LEDGER: &str = "\
option \"operating_currency\" \"USD\"
2020-01-01 open Assets:Invest:Broker
2020-01-01 open Assets:Cash
2020-01-01 open Income:Dividends

2020-01-01 * \"Buy 10 ACME\"
  Assets:Invest:Broker  10 ACME {100 USD}
  Assets:Cash

2020-07-01 * \"Dividend\"
  Assets:Cash  20 USD
  Income:Dividends

2021-01-01 price ACME  120 USD
";

    fn scope_args() -> (Vec<String>, Vec<String>) {
        (
            vec!["Assets:Invest".to_string()],
            vec!["Income".to_string()],
        )
    }

    #[test]
    fn budget_exposes_recurring_usage_exactly() {
        let state = SessionState::from_source(
            r#"2024-01-01 open Expenses:Food
2024-01-01 open Assets:Cash
2024-01-01 custom "budget" Expenses:Food "monthly" 3 EUR
2024-01-01 * "Expense"
  Expenses:Food 1 EUR
  Assets:Cash
"#,
        );
        let budget = state.budget("2024-01-01", "2024-02-01", false, "").unwrap();
        assert_eq!(budget.rows[0].used.as_deref(), Some("(1 / 3)"));
        assert_eq!(budget.totals[0].used.as_deref(), Some("(1 / 3)"));
    }

    /// Drift guard (canonical-function discipline): `session.returns` must equal
    /// [`rustledger_query::scope_returns`] over the same interpolated, pad-expanded
    /// stream. That helper is the SAME composition the CLI's `report returns`
    /// calls, so equality here pins the component against the CLI's returns path
    /// — not merely against a private copy of the engine wiring.
    #[test]
    fn returns_matches_shared_helper() {
        let state = SessionState::from_source(LEDGER);
        assert!(
            state.info().errors.is_empty(),
            "fixture must load: {:?}",
            state.info().errors
        );
        let (inv, inc) = scope_args();

        let via = state
            .returns(&inv, &inc, "USD", "2021-01-01")
            .expect("returns computes");

        // The shared helper both surfaces route through (CLI report_returns and
        // session.returns), so agreement here == CLI parity, not a self-check.
        let padded = rustledger_booking::merge_with_padding(
            state.require_financial_state().unwrap(),
            state.padding.clone(),
        );
        let scope = rustledger_returns::Scope::new(inv, inc);
        let end = "2021-01-01".parse().expect("date");
        let shared = rustledger_query::scope_returns(&padded, &scope, "USD", end)
            .expect("shared helper computes");

        // Decimal fields (rust_decimal → deterministic) are exact strings.
        assert_eq!(via.cash_flows, u32::try_from(shared.cash_flows).unwrap());
        assert_eq!(via.invested, shared.invested.to_string());
        assert_eq!(via.distributions, shared.distributions.to_string());
        assert_eq!(via.current_value, shared.current_value.to_string());
        // Rates are the same in-process computation, so identical; compare with
        // a tolerance anyway (clippy forbids exact float `==`).
        let same_rate = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(x), Some(y)) => (x - y).abs() < 1e-12,
            (None, None) => true,
            _ => false,
        };
        assert!(same_rate(via.money_weighted, shared.money_weighted));
        assert!(same_rate(via.time_weighted, shared.time_weighted));

        // Value anchors (numeric parse tolerates 1000 vs 1000.00 formatting).
        assert!((via.invested.parse::<f64>().unwrap() - 1000.0).abs() < 1e-9);
        assert!((via.current_value.parse::<f64>().unwrap() - 1200.0).abs() < 1e-9);
        assert!(
            via.money_weighted.is_some_and(|r| r > 0.0),
            "a held gain must yield a positive money-weighted return, got {:?}",
            via.money_weighted
        );
    }

    /// Empty `currency` falls back to the ledger's first `operating_currency`,
    /// matching the CLI's `--currency`-optional behavior.
    #[test]
    fn returns_currency_falls_back_to_operating() {
        let state = SessionState::from_source(LEDGER);
        let (inv, inc) = scope_args();
        let explicit = state.returns(&inv, &inc, "USD", "2021-01-01").unwrap();
        let fallback = state.returns(&inv, &inc, "", "2021-01-01").unwrap();
        assert_eq!(explicit.invested, fallback.invested);
        assert_eq!(explicit.current_value, fallback.current_value);
        // Same computation, so the money-weighted rate matches (tolerance
        // comparison — clippy forbids exact float `==`).
        match (explicit.money_weighted, fallback.money_weighted) {
            (Some(a), Some(b)) => assert!((a - b).abs() < 1e-12),
            (None, None) => {}
            other => panic!("currency fallback changed the rate: {other:?}"),
        }
    }

    #[test]
    fn returns_rejects_bad_end_date() {
        let state = SessionState::from_source(LEDGER);
        let (inv, inc) = scope_args();
        assert!(state.returns(&inv, &inc, "USD", "").is_err());
        assert!(state.returns(&inv, &inc, "USD", "not-a-date").is_err());
    }

    #[test]
    fn returns_errors_without_reporting_currency() {
        // No `operating_currency` and an empty `currency` arg → actionable error
        // rather than a return silently reported in the wrong currency.
        const NO_CCY: &str = "\
2020-01-01 open Assets:Invest:Broker
2020-01-01 open Assets:Cash
2020-01-01 * \"Buy\"
  Assets:Invest:Broker  10 ACME {100 USD}
  Assets:Cash
2021-01-01 price ACME  120 USD
";
        let state = SessionState::from_source(NO_CCY);
        let (inv, inc) = scope_args();
        let err = state.returns(&inv, &inc, "", "2021-01-01").unwrap_err();
        assert!(err.contains("reporting currency"), "got: {err}");
    }

    #[test]
    fn returns_rejects_recovered_parse_error() {
        const PARSE_ERR: &str = "\
option \"operating_currency\" \"USD\"
2020-01-01 open Assets:Invest:Broker
this line is not a valid directive @#$
";
        let state = SessionState::from_source(PARSE_ERR);
        assert!(!state.info().errors.is_empty(), "fixture must load-error");
        let (inv, inc) = scope_args();
        assert!(state.returns(&inv, &inc, "USD", "2021-01-01").is_err());
    }

    #[test]
    fn returns_rejects_failed_booking() {
        const OVERSELL: &str = "\
option \"operating_currency\" \"USD\"
2020-01-01 open Assets:Invest:Broker
2020-01-01 open Assets:Cash
2020-01-01 * \"Buy 5 ACME\"
  Assets:Invest:Broker  5 ACME {100 USD}
  Assets:Cash
2020-06-01 * \"Sell 10 — more than held\"
  Assets:Invest:Broker  -10 ACME {}
  Assets:Cash  1000 USD
2021-01-01 price ACME  120 USD
";
        let state = SessionState::from_source(OVERSELL);
        assert!(
            !state.info().errors.is_empty(),
            "over-sell must surface as a booking load error"
        );
        let (inv, inc) = scope_args();
        assert!(state.returns(&inv, &inc, "USD", "2021-01-01").is_err());
    }

    #[test]
    fn incomplete_sale_blocks_held_reports() {
        use rustledger_core::{Amount, CostNumber, CostSpec, Number, Posting, Price, Transaction};
        let dt = |m, day| rustledger_core::naive_date(2020, m, day).unwrap();
        let buy = Transaction::new(dt(1, 1), "buy")
            .with_synthesized_posting(
                Posting::new("Assets:Invest:Broker", Amount::new(Number::from(5), "ACME"))
                    .with_cost(
                        CostSpec::empty()
                            .with_number(CostNumber::PerUnit {
                                value: Number::from(100),
                            })
                            .with_currency("USD"),
                    ),
            )
            .with_synthesized_posting(Posting::new(
                "Assets:Cash",
                Amount::new(Number::from(-500), "USD"),
            ));
        let sell = Transaction::new(dt(6, 1), "oversell")
            .with_synthesized_posting(
                Posting::new(
                    "Assets:Invest:Broker",
                    Amount::new(Number::from(-10), "ACME"),
                )
                .with_cost(CostSpec::empty()),
            )
            .with_synthesized_posting(Posting::new(
                "Assets:Cash",
                Amount::new(Number::from(1000), "USD"),
            ));
        let price = Price::new(dt(12, 31), "ACME", Amount::new(Number::from(120), "USD"));
        let core = [
            rustledger_core::Directive::Transaction(buy),
            rustledger_core::Directive::Transaction(sell),
            rustledger_core::Directive::Price(price),
        ];
        let wit: Vec<_> = core
            .iter()
            .map(|d| super::directive_from_core(d, 0, "<test>"))
            .collect();
        let state = SessionState::from_entries(&wit);
        assert!(state.info().errors[0].message.contains("entry 2"));
        let (inv, inc) = scope_args();
        assert!(state.returns(&inv, &inc, "USD", "2020-12-31").is_err());
    }
}

#[cfg(test)]
mod format_policy_tests {
    use super::SessionState;

    /// Both grouping tiers, over the FFI `session.format` surface.
    ///
    /// This surface honors `render_commas` and per-commodity `render_commas:`
    /// declarations — deliberately, per the doc on `SessionState::format`: the
    /// session holds the ledger's options, and the boundary a machine consumer
    /// crosses here is the PARSER, whose grammar admits grouped numerals.
    ///
    /// Nothing verified it. Deleting the flag from this path used to pass the
    /// entire workspace suite, because the construction was a second private
    /// copy of the loader's `build_display_context` and no test rendered
    /// through it. `DisplayContext::from_directives` now takes the flag as a
    /// parameter, so dropping it is a compile error rather than a silent
    /// downgrade — and this pins the behavior itself.
    const LEDGER: &str = "\
option \"render_commas\" \"TRUE\"

2024-01-01 commodity USD
2024-01-01 commodity JPY
  render_commas: FALSE

2024-01-01 open Assets:Bank
2024-01-01 open Assets:Yen
2024-01-01 open Equity:Open

2024-02-01 * \"big usd\"
  Assets:Bank    1234567.89 USD
  Equity:Open   -1234567.89 USD

2024-02-02 * \"big jpy\"
  Assets:Yen     9876543 JPY
  Equity:Open   -9876543 JPY
";

    #[test]
    fn format_honors_both_grouping_tiers() {
        let out = SessionState::from_source(LEDGER)
            .format()
            .expect("format succeeds");

        assert!(
            out.contains("1,234,567.89"),
            "the ledger-wide render_commas must group USD; got:\n{out}",
        );
        // The per-commodity opt-OUT is the half a global-only implementation
        // passes anyway, so it is the one that matters here.
        assert!(
            out.contains("9876543 JPY"),
            "JPY declares render_commas: FALSE and must stay ungrouped; got:\n{out}",
        );
        assert!(
            !out.contains("9,876,543"),
            "JPY was grouped despite its own declaration; got:\n{out}",
        );
    }

    /// Without `render_commas`, nothing groups — so the assertions above pin
    /// the OPTION rather than "this surface always groups".
    #[test]
    fn format_leaves_an_undeclared_ledger_ungrouped() {
        let plain = LEDGER.replace("option \"render_commas\" \"TRUE\"\n", "");
        let out = SessionState::from_source(&plain)
            .format()
            .expect("format succeeds");
        assert!(
            out.contains("1234567.89") && !out.contains("1,234,567.89"),
            "an undeclared ledger must not group; got:\n{out}",
        );
    }
}

#[cfg(test)]
mod account_type_tests {
    use super::SessionState;

    /// A renamed root classifies through the ledger's own names (#1964).
    ///
    /// `util.get-account-type` hardcodes the English roots, so it answers
    /// `unknown` for `Depenses:Food` while `report balsheet` — going through
    /// `AccountTypes`, the canonical — classifies it as Expenses. Two answers
    /// for one ledger depending on which surface is asked. This pins that the
    /// session agrees with the reports.
    const RENAMED: &str = "\
option \"name_expenses\" \"Depenses\"

2024-01-01 open Assets:Bank
2024-01-01 open Depenses:Food

2024-02-01 * \"lunch\"
  Depenses:Food   10.00 USD
  Assets:Bank    -10.00 USD
";

    #[test]
    fn account_type_honors_a_renamed_root() {
        let session = SessionState::from_source(RENAMED);
        assert_eq!(
            session.account_type("Depenses:Food"),
            "expenses",
            "the configured root must classify as Expenses",
        );

        // Non-vacuity, and the actual bug: the ledger-free utility cannot see
        // the rename, so it disagrees. If this ever starts returning
        // "Expenses" the utility gained ledger awareness and the two surfaces
        // no longer need separating.
        assert_eq!(
            super::get_account_type("Depenses:Food"),
            "unknown",
            "util.get-account-type is ledger-free and cannot see the rename",
        );
    }

    #[test]
    fn account_type_still_answers_for_default_roots() {
        let session = SessionState::from_source(RENAMED);
        assert_eq!(session.account_type("Assets:Bank"), "assets");
        // `Expenses:` is NOT a root on this ledger — it was renamed away, so
        // the canonical rejects it. Pins that the method reads the config
        // rather than accepting both spellings.
        assert_eq!(
            session.account_type("Expenses:Food"),
            "unknown",
            "the English root is not configured on this ledger",
        );
    }

    #[test]
    fn account_type_rejects_an_unknown_root() {
        let session = SessionState::from_source(RENAMED);
        assert_eq!(session.account_type("Nonsense:Thing"), "unknown");
    }
}

#[cfg(test)]
mod global_booking_method_tests {
    //! #2386: every component query path realizes `BALANCES` with the
    //! ledger's `option "booking_method"`, not a hardcoded default.
    //!
    //! Under a global NONE the sale at `{90 USD}`, a cost no lot has, books as
    //! its own `-2 X {90 USD}` lot (beancount 3.2.3 holds the same). Replayed
    //! under STRICT it reads as a reduction that finds no lot, and `BALANCES`
    //! failed with "No matching lot".

    use super::SessionState;

    const GLOBAL_NONE: &str = "\
option \"booking_method\" \"NONE\"
2020-01-01 open Assets:Stock
2020-01-01 open Assets:Cash
2020-01-02 * \"buy\"
  Assets:Stock  5 X {100 USD}
  Assets:Cash  -500 USD
2020-01-03 * \"sell at a cost no lot has\"
  Assets:Stock  -2 X {90 USD}
  Assets:Cash   180 USD
";

    fn assert_both_lots(result: &super::out::QueryResult, surface: &str) {
        assert!(
            result.errors.is_empty(),
            "{surface}: BALANCES must not error: {:?}",
            result.errors
        );
        let rows = format!("{:?}", result.rows);
        for number in ["\"100\"", "\"90\"", "\"-2\"", "\"5\""] {
            assert!(
                rows.contains(number),
                "{surface}: BALANCES must hold 5 X {{100 USD}} and -2 X {{90 USD}}, \
                 missing {number}: {rows}"
            );
        }
    }

    #[test]
    fn query_realizes_with_the_global_booking_method() {
        assert_both_lots(&super::query(GLOBAL_NONE, "BALANCES"), "query");
    }

    #[test]
    fn batch_realizes_with_the_global_booking_method() {
        let batch = super::batch(GLOBAL_NONE, &["BALANCES".to_owned()]);
        assert_both_lots(&batch.queries[0], "batch");
    }

    #[test]
    fn session_realizes_with_the_global_booking_method() {
        let session = SessionState::from_source(GLOBAL_NONE);
        assert_both_lots(&session.query("BALANCES"), "session");
    }
}

/// A session keeps the tables its `CREATE TABLE`s make for its later queries
/// (#2579). Each `query` built a fresh executor, so a table was gone by the
/// next call.
#[cfg(test)]
mod session_created_tables {
    use super::SessionState;

    const LEDGER: &str = "2024-01-01 open Assets:Cash\n\
        2024-01-01 open Expenses:Food\n\
        2024-01-02 * \"lunch\"\n  Expenses:Food  10 USD\n  Assets:Cash\n";

    fn ok(result: &super::out::QueryResult, query: &str) {
        assert!(result.errors.is_empty(), "{query}: {:?}", result.errors);
    }

    #[test]
    fn a_table_made_by_one_query_is_there_for_the_next() {
        let session = SessionState::from_source(LEDGER);
        let create = "CREATE TABLE spent AS SELECT account, number WHERE number > 0";
        ok(&session.query(create), create);
        let result = session.query("SELECT account FROM spent");
        ok(&result, "SELECT account FROM spent");
        assert_eq!(result.rows.len(), 1);

        // INSERT reaches the same table.
        let insert = "INSERT INTO spent VALUES ('Expenses:Rent', 5)";
        ok(&session.query(insert), insert);
        assert_eq!(session.query("SELECT * FROM spent").rows.len(), 2);

        // A failed query leaves the tables as they were.
        assert!(!session.query("SELECT nosuch FROM spent").errors.is_empty());
        assert!(!session.query(create).errors.is_empty(), "already exists");
        assert_eq!(session.query("SELECT * FROM spent").rows.len(), 2);

        // Each session has its own, and the free functions none.
        let other = SessionState::from_source(LEDGER);
        assert!(!other.query("SELECT * FROM spent").errors.is_empty());
        ok(&super::query(LEDGER, create), create);
        assert!(
            !super::query(LEDGER, "SELECT * FROM spent")
                .errors
                .is_empty()
        );
    }
}

#[cfg(test)]
mod format_source_tests {
    /// `format.source` is best-effort: it formats a file with parse errors,
    /// and must keep the text the parser could not read (#2794). It used to
    /// rebuild `open Assets:A junk` as `open Assets:A`, erasing the error.
    #[test]
    fn test_format_source_keeps_unparsable_text_in_a_directive() {
        let src = "2024-01-01 open Assets:A junk\n2024-01-02 *\n  Assets:A    1 USD\n  Assets:B\n";
        assert_eq!(
            super::format_source(src),
            "2024-01-01 open Assets:A junk\n2024-01-02 *\n  Assets:A  1 USD\n  Assets:B\n"
        );
    }
}

/// Every FFI query entry point resolves the source-location columns and
/// `#balances.discrepancy` (#2823, #2825), the same way the CLI does.
///
/// They read NULL here: the FFI built a bare executor with no source map and
/// no discrepancies. All entry points now go through `Executor::for_ledger`;
/// discrepancies are recomputed only when a query reads them, so the loads
/// stay load-only. Expected values are bean-query's (beanquery 0.2.0).
#[cfg(test)]
mod query_sources_tests {
    use super::wit;

    const LEDGER: &str = "2024-01-01 open Assets:Bank
2024-01-01 open Equity:Opening
2024-01-02 *
  Assets:Bank     10 USD
  Equity:Opening
2024-01-05 balance Assets:Bank 999.00 USD
";

    const QUERIES: [&str; 3] = [
        "SELECT filename, lineno, location FROM postings LIMIT 1",
        "SELECT meta('lineno'), entry_meta('filename') LIMIT 1",
        "SELECT account, discrepancy FROM #balances",
    ];

    fn cell(value: &wit::QueryValue) -> String {
        match value {
            wit::QueryValue::Null => "NULL".to_string(),
            wit::QueryValue::Text(s) | wit::QueryValue::Number(s) => s.clone(),
            wit::QueryValue::Amount(a) => format!("{} {}", a.number, a.currency),
            other => panic!("unexpected cell {other:?}"),
        }
    }

    fn rows(result: &super::out::QueryResult) -> Vec<Vec<String>> {
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        result
            .rows
            .iter()
            .map(|row| row.iter().map(cell).collect())
            .collect()
    }

    /// bean-query's answers on [`LEDGER`] loaded as `name`.
    fn expected(name: &str) -> Vec<Vec<Vec<String>>> {
        vec![
            vec![vec![
                name.to_string(),
                "4".to_string(),
                format!("{name}:4:"),
            ]],
            vec![vec!["4".to_string(), name.to_string()]],
            vec![vec!["Assets:Bank".to_string(), "-989.00 USD".to_string()]],
        ]
    }

    #[test]
    fn test_query_resolves_sources_and_discrepancy() {
        let got: Vec<_> = QUERIES
            .iter()
            .map(|q| rows(&super::query(LEDGER, q)))
            .collect();
        assert_eq!(got, expected("<string>"));
    }

    #[test]
    fn test_batch_resolves_sources_and_discrepancy() {
        let queries: Vec<String> = QUERIES.iter().map(|q| (*q).to_string()).collect();
        let batch = super::batch(LEDGER, &queries);
        let got: Vec<_> = batch.queries.iter().map(rows).collect();
        assert_eq!(got, expected("<string>"));
    }

    #[test]
    fn test_session_from_source_resolves_sources_and_discrepancy() {
        let session = super::SessionState::from_source(LEDGER);
        let got: Vec<_> = QUERIES.iter().map(|q| rows(&session.query(q))).collect();
        assert_eq!(got, expected("<string>"));
    }

    /// Every query surface pads as the ledger's mode says (#3239): in raw
    /// mode beancount's `pad` plugin does not run, so bean-query 3.2.3 sums
    /// no padding and neither do these, unless the source declares
    /// `beancount.ops.pad`. The same for the `load` surface's opt-in
    /// expansion.
    #[test]
    fn test_query_surfaces_follow_raw_mode() {
        let body = "2024-01-01 open Assets:A\n\
                    2024-01-01 open Equity:O\n\
                    2024-01-02 pad Assets:A Equity:O\n\
                    2024-01-03 balance Assets:A 10 USD\n";
        let q = "SELECT account, units(position) ORDER BY account";
        let padded = vec![
            vec!["Assets:A".to_string(), "10 USD".to_string()],
            vec!["Equity:O".to_string(), "-10 USD".to_string()],
        ];
        let raw = "option \"plugin_processing_mode\" \"raw\"\n";
        for (source, expected) in [
            (body.to_string(), padded.clone()),
            (format!("{raw}{body}"), Vec::new()),
            (format!("{raw}plugin \"beancount.ops.pad\"\n{body}"), padded),
        ] {
            assert_eq!(rows(&super::query(&source, q)), expected, "{source}");
            let session = super::SessionState::from_source(&source);
            assert_eq!(rows(&session.query(q)), expected, "{source}");
            let batch = super::batch(&source, &[q.to_string()]);
            assert_eq!(rows(&batch.queries[0]), expected, "{source}");
            let synths = super::load(&source, "<string>", true)
                .entries
                .iter()
                .filter(|e| matches!(e, wit::Directive::Transaction(t) if t.flag == "P"))
                .count();
            assert_eq!(synths, expected.len() / 2, "{source}");
        }
    }

    /// A temp file holding [`LEDGER`], removed on drop.
    struct TempLedger(std::path::PathBuf);

    impl TempLedger {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rl-query-sources-{tag}-{}.beancount",
                std::process::id()
            ));
            std::fs::write(&path, LEDGER).expect("write the ledger");
            Self(path)
        }
    }

    impl Drop for TempLedger {
        fn drop(&mut self) {
            std::fs::remove_file(&self.0).expect("remove the ledger");
        }
    }

    #[test]
    fn test_session_from_file_resolves_sources_and_discrepancy() {
        let file = TempLedger::new("session");
        let session = super::SessionState::from_file(&file.0.display().to_string(), false, &[]);
        let name = session
            .query(QUERIES[0])
            .rows
            .first()
            .map(|row| cell(&row[0]))
            .expect("a row");
        let got: Vec<_> = QUERIES.iter().map(|q| rows(&session.query(q))).collect();
        assert_eq!(got, expected(&name));
        assert!(name.ends_with(".beancount"), "{name}");
    }

    /// Entries the host hands in carry no source: their source columns and
    /// discrepancies read NULL, as documented.
    #[test]
    fn test_query_entries_reads_null_sources() {
        let loaded = super::ffi::helpers::load_source(LEDGER);
        let entries: Vec<wit::Directive> = loaded
            .directives
            .iter()
            .map(|d| super::directive_from_core(d, 0, "<entries>"))
            .collect();
        let got = rows(&super::query_entries(&entries, QUERIES[0], false));
        assert_eq!(got, vec![vec!["NULL", "NULL", "NULL"]]);
        let got = rows(&super::query_entries(&entries, QUERIES[2], false));
        assert_eq!(got, vec![vec!["Assets:Bank", "NULL"]]);
    }

    /// Drift guard: the FFI answers what the CLI's query path answers on the
    /// same file. The CLI path is a validating load handed to
    /// `Executor::for_ledger` with `LedgerContext::from_ledger`, as
    /// `rledger query` does; the FFI loads without validation and recomputes
    /// discrepancies on demand.
    #[test]
    fn test_ffi_query_answers_like_the_cli_path() {
        let file = TempLedger::new("drift");
        let ledger = rustledger_loader::load(
            &file.0,
            &rustledger_loader::LoadOptions {
                validate: true,
                ..Default::default()
            },
        )
        .expect("loads");
        let directives = rustledger_booking::merge_with_padding_spanned(
            &ledger.directives,
            ledger.options.padding(),
        );
        let mut executor = rustledger_query::Executor::for_ledger(
            &directives,
            &ledger.source_map,
            rustledger_query::executor::LedgerContext::from_ledger(&ledger),
        );
        let session = super::SessionState::from_file(&file.0.display().to_string(), false, &[]);
        for q in QUERIES {
            let cli: Vec<Vec<String>> = executor
                .execute(&rustledger_query::parse(q).expect("parses"))
                .expect("runs")
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(super::query_value)
                        .map(|v| cell(&v))
                        .collect()
                })
                .collect();
            assert_eq!(rows(&session.query(q)), cli, "{q}");
        }
    }
}

/// `query-file` / `batch-file` load the ledger as a file, so its includes
/// resolve and the source columns name the real files, as bean-query's do
/// (#2825); plugin-created directives name their plugin.
#[cfg(test)]
mod query_file_sources_tests {
    use super::wit;

    fn cell(value: &wit::QueryValue) -> String {
        match value {
            wit::QueryValue::Null => "NULL".to_string(),
            wit::QueryValue::Text(s) | wit::QueryValue::Number(s) => s.clone(),
            wit::QueryValue::Amount(a) => format!("{} {}", a.number, a.currency),
            other => panic!("unexpected cell {other:?}"),
        }
    }

    fn rows(result: &super::out::QueryResult) -> Vec<Vec<String>> {
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        result
            .rows
            .iter()
            .map(|row| row.iter().map(cell).collect())
            .collect()
    }

    /// A ledger split over an include, in a fresh temp directory removed on
    /// drop: `main.beancount` opens the accounts and includes `txn.beancount`.
    struct Tree(std::path::PathBuf);

    impl Tree {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("rl-query-file-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create the directory");
            std::fs::write(
                dir.join("main.beancount"),
                "2024-01-01 open Assets:Bank\n2024-01-01 open Equity:Opening\ninclude \"txn.beancount\"\n",
            )
            .expect("write main");
            std::fs::write(
                dir.join("txn.beancount"),
                "2024-01-02 *\n  Assets:Bank     10 USD\n  Equity:Opening\n",
            )
            .expect("write txn");
            Self(dir)
        }

        fn main(&self) -> String {
            self.0.join("main.beancount").display().to_string()
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).expect("remove the directory");
        }
    }

    const Q: &str = "SELECT filename, lineno, location FROM postings LIMIT 1";

    /// The posting is in the INCLUDED file, at its line 2.
    fn expected(tree: &Tree) -> Vec<Vec<String>> {
        let txn = std::fs::canonicalize(tree.0.join("txn.beancount"))
            .expect("canonical")
            .display()
            .to_string();
        vec![vec![txn.clone(), "2".to_string(), format!("{txn}:2:")]]
    }

    #[test]
    fn test_query_file_resolves_includes_and_real_paths() {
        let tree = Tree::new("query");
        assert_eq!(rows(&super::query_file(&tree.main(), Q)), expected(&tree));
    }

    #[test]
    fn test_batch_file_resolves_includes_and_real_paths() {
        let tree = Tree::new("batch");
        let batch = super::batch_file(&tree.main(), &[Q.to_string(), Q.to_string()]);
        assert!(batch.load.errors.is_empty(), "{:?}", batch.load.errors);
        let got: Vec<_> = batch.queries.iter().map(rows).collect();
        assert_eq!(got, vec![expected(&tree), expected(&tree)]);
    }

    /// bean-query 0.2.0: an Open `auto_accounts` created reports filename
    /// `<auto_accounts>` and its position in the plugin's output as lineno.
    #[test]
    fn test_query_refuses_plugin_generated_opens() {
        let src = "plugin \"beancount.plugins.auto_accounts\"\n\n2024-01-02 *\n  Assets:Bank     10 USD\n  Equity:Opening\n";
        let result = super::query(src, "SELECT filename, lineno FROM #entries");
        assert!(result.rows.is_empty());
        assert!(
            result
                .errors
                .iter()
                .any(|e| e.code.as_deref() == Some("PLUGIN_WRITE"))
        );
    }

    /// The same through a FILE: `query-file`, `batch-file` and a session from
    /// the file name the plugin, as the CLI does. They read NULL, the loader's
    /// placeholder flattened to `<unknown>`, 0. The session's entries keep
    /// that fingerprint.
    #[test]
    fn test_file_queries_refuse_plugin_generated_opens() {
        let tree = Tree::new("auto-accounts");
        std::fs::write(
            tree.0.join("main.beancount"),
            "plugin \"beancount.plugins.auto_accounts\"\n\n2024-01-02 *\n  Assets:Bank     10 USD\n  Equity:Opening\n",
        )
        .expect("write main");
        let q = "SELECT type, filename, lineno FROM #entries WHERE type = 'open' ORDER BY lineno";
        let result = super::query_file(&tree.main(), q);
        assert!(
            result.rows.is_empty()
                && result
                    .errors
                    .iter()
                    .any(|e| e.code.as_deref() == Some("PLUGIN_WRITE"))
        );
        let batch = super::batch_file(&tree.main(), &[q.to_string()]);
        assert!(batch.queries.iter().all(|r| r.rows.is_empty()));
        for plugins in [vec![], vec!["noduplicates".to_string()]] {
            let session = super::SessionState::from_file(&tree.main(), false, &plugins);
            let result = session.query(q);
            assert!(
                result.rows.is_empty()
                    && result
                        .errors
                        .iter()
                        .any(|e| e.code.as_deref() == Some("PLUGIN_WRITE"))
            );
            assert!(session.snapshot.is_none());
            assert!(session.info().entries.is_empty());
        }
    }

    /// The duplicate file is complete. Cycles, missing and denied inputs
    /// leave no snapshot, including on the batch and held-session APIs.
    #[test]
    fn file_queries_require_complete_includes() {
        let opens = "2024-01-01 open Assets:Bank\n2024-01-01 open Equity:Opening\n";
        let txn = "2024-01-02 *\n  Assets:Bank     10 USD\n  Equity:Opening\n";
        let cases = [
            (
                "duplicate",
                "include \"txn.beancount\"\ninclude \"txn.beancount\"\n",
                String::new(),
                "Duplicate filename parsed",
            ),
            (
                "cycle",
                "include \"txn.beancount\"\n",
                "include \"main.beancount\"\n".to_string(),
                "include cycle",
            ),
            (
                "glob",
                "include \"txn.beancount\"\ninclude \"missing/*.beancount\"\n",
                String::new(),
                "does not match any files",
            ),
        ];
        for (tag, includes, txn_tail, message) in cases {
            let tree = Tree::new(tag);
            std::fs::write(tree.0.join("main.beancount"), format!("{opens}{includes}"))
                .expect("write main");
            std::fs::write(tree.0.join("txn.beancount"), format!("{txn}{txn_tail}"))
                .expect("write txn");
            let reported = |errors: &[wit::Error]| {
                assert_eq!(errors.len(), 1, "{tag}: {errors:?}");
                assert!(errors[0].message.contains(message), "{tag}: {errors:?}");
            };
            let answered = |result: &super::out::QueryResult| {
                reported(&result.errors);
                let got: Vec<Vec<String>> = result
                    .rows
                    .iter()
                    .map(|row| row.iter().map(cell).collect())
                    .collect();
                if tag == "duplicate" {
                    assert_eq!(got, expected(&tree), "{tag}");
                } else {
                    assert!(got.is_empty() && result.columns.is_empty(), "{tag}");
                }
            };
            answered(&super::query_file(&tree.main(), Q));
            let batch = super::batch_file(&tree.main(), &[Q.to_string()]);
            reported(&batch.load.errors);
            answered(&batch.queries[0]);
            let session =
                super::SessionState::from_file(&tree.main(), false, &["noduplicates".to_string()]);
            answered(&session.query(Q));
        }

        let tree = Tree::new("outside");
        std::fs::write(
            tree.0.join("main.beancount"),
            "include \"txn.beancount\"\ninclude \"../outside.beancount\"\n",
        )
        .expect("write main");
        let answered = super::query_file(&tree.main(), Q);
        assert!(
            answered.rows.is_empty()
                && answered
                    .errors
                    .iter()
                    .any(|e| e.message.contains("path traversal")),
            "{answered:?}"
        );
    }

    /// The discrepancy rerun runs the session's plugins after the file's
    /// own, as `from_file` ran them, so it validates the data the session's
    /// queries see.
    #[test]
    fn test_session_rerun_runs_the_session_plugins() {
        let tree = Tree::new("plugins");
        let plugins = vec!["noduplicates".to_string()];
        let session = super::SessionState::from_file(&tree.main(), false, &plugins);
        let names: Vec<_> = session
            .rerun_options()
            .extra_plugins
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, plugins);
        assert!(
            super::SessionState::from_file(&tree.main(), false, &[])
                .rerun_options()
                .extra_plugins
                .is_empty()
        );
    }
}

/// The FFI side of the drift guard for the rule for whether a file-based query
/// answers despite load errors (#2861). The same ledgers the loader, CLI and
/// WASM tests run must give exactly the same rows here, or refuse, reporting
/// the same load error.
#[cfg(test)]
mod query_answer_rule {
    include!("../../rustledger-loader/tests/query_answer_rule/cases.rs");

    use super::wit;

    /// Write `case`'s files under a fresh directory; return it with the entry.
    fn write_case(case: &QueryRuleCase) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, text) in case.files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, text).expect("write");
        }
        let entry = dir
            .path()
            .join(case.entry)
            .to_str()
            .expect("utf-8 path")
            .to_string();
        (dir, entry)
    }

    fn text(value: &wit::QueryValue) -> String {
        match value {
            wit::QueryValue::Text(s) => s.clone(),
            other => panic!("expected a narration, got {other:?}"),
        }
    }

    /// `result` is exactly `case`'s answer: its rows, or a refusal, with its
    /// load error among the reported errors.
    fn check(case: &QueryRuleCase, surface: &str, result: &super::out::QueryResult) {
        let context = format!("{} via {surface}: {result:?}", case.name);
        let got: Vec<String> = result
            .rows
            .iter()
            .map(|row| {
                assert_eq!(row.len(), 1, "{context}");
                text(&row[0])
            })
            .collect();
        if let Some(rows) = case.rows {
            assert_eq!(got, rows, "{context}");
        } else {
            assert!(got.is_empty(), "{context}");
            assert!(!result.errors.is_empty(), "{context}");
        }
        if let Some(error) = case.error {
            assert!(
                result.errors.iter().any(|e| e.message.contains(error)),
                "`{error}` not reported: {context}"
            );
        }
    }

    #[test]
    fn test_file_queries_answer_or_refuse_by_the_shared_rule() {
        for case in QUERY_RULE_CASES {
            let (_dir, entry) = write_case(case);
            // `query-file`, `batch-file` and a session without
            // `allow-unrestricted-includes` confine includes to the tree.
            if case.confinement != Confinement::UnconfinedOnly {
                check(
                    case,
                    "query-file",
                    &super::query_file(&entry, QUERY_RULE_QUERY),
                );
                let batch = super::batch_file(&entry, &[QUERY_RULE_QUERY.to_string()]);
                check(case, "batch-file", &batch.queries[0]);
                let session = super::SessionState::from_file(&entry, false, &[]);
                check(
                    case,
                    "session.from-file (confined)",
                    &session.query(QUERY_RULE_QUERY),
                );
            }
            if case.confinement != Confinement::ConfinedOnly {
                let session = super::SessionState::from_file(&entry, true, &[]);
                check(
                    case,
                    "session.from-file (unrestricted)",
                    &session.query(QUERY_RULE_QUERY),
                );
            }
        }
    }

    /// The source-text surfaces follow the same rule (#2882) on the cases
    /// whose ledger is one file: `query`, `batch` and a session from source.
    /// Before, each refused over any load error, so the plugin-error case
    /// returned no rows.
    #[test]
    fn test_source_queries_answer_or_refuse_by_the_shared_rule() {
        let mut ran = 0;
        for case in QUERY_RULE_CASES.iter().filter(|c| c.source_text) {
            ran += 1;
            let source = case
                .files
                .iter()
                .find(|(path, _)| *path == case.entry)
                .expect("the entry file")
                .1;
            check(case, "query", &super::query(source, QUERY_RULE_QUERY));
            let batch = super::batch(source, &[QUERY_RULE_QUERY.to_string()]);
            check(case, "batch", &batch.queries[0]);
            if case.rows.is_none() {
                // The refusal names itself; the cause is in the load.
                assert_eq!(
                    batch.queries[0].errors[0].message,
                    super::BATCH_REFUSED,
                    "{}",
                    case.name
                );
                // A rejected `booking_method` is not a load error (#2911);
                // its reason travels with the refusal instead.
                assert!(
                    !batch.load.errors.is_empty()
                        || batch.queries[0]
                            .errors
                            .iter()
                            .any(|e| e.message.contains("booking_method")),
                    "{}",
                    case.name
                );
            }
            let session = super::SessionState::from_source(source);
            check(
                case,
                "session from source",
                &session.query(QUERY_RULE_QUERY),
            );
        }
        assert!(ran >= 4, "only {ran} source-text cases");
    }
}

/// Drift guard (#2901): `validate` and `load` validate with the ledger's own
/// options, as `rledger check` does. They used to validate with a default
/// set that ignored `tolerance_multiplier`.
#[cfg(test)]
mod validation_options_tests {
    const HELD: &str = "option \"tolerance_multiplier\" \"2\"\n\
        2024-01-01 open Assets:A\n2024-01-01 open Equity:O\n\
        2024-01-02 * \"x\"\n  Assets:A  99.97 USD\n  Equity:O\n";
    const BALANCE: &str = "2024-01-10 balance Assets:A 100.00 USD\n";
    const PAD: &str = "2024-01-03 pad Assets:A Equity:O\n";

    /// The messages `rledger check` reports for `source`: a validating load
    /// of it as a file.
    fn check(source: &str) -> Vec<String> {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ledger.beancount");
        std::fs::write(&path, source).expect("write the ledger");
        let ledger = rustledger_loader::load(
            &path,
            &rustledger_loader::LoadOptions {
                validate: true,
                ..Default::default()
            },
        )
        .expect("loads");
        ledger.errors.iter().map(|e| e.message.clone()).collect()
    }

    #[test]
    fn validation_and_load_always_compare_exactly() {
        let padded = format!("{HELD}{PAD}{BALANCE}");
        let unpadded = format!("{HELD}{BALANCE}");
        for (source, expected) in [
            (padded.as_str(), Vec::new()),
            (
                unpadded.as_str(),
                vec!["Balance failed for Assets:A: expected 100.00 USD, got 99.97 USD".to_string()],
            ),
        ] {
            let check = check(source);
            assert_eq!(check, expected, "rledger check");
            let validate: Vec<String> = super::validate(source)
                .errors
                .iter()
                .map(|e| e.message.clone())
                .collect();
            assert_eq!(validate, check, "validate");
            for expand in [false, true] {
                let load: Vec<String> = super::load(source, "ledger.beancount", expand)
                    .errors
                    .iter()
                    .map(|e| e.message.clone())
                    .collect();
                assert_eq!(load, check, "load, expand_pads {expand}");
            }
        }
    }
}

/// The FFI side of the drift guard against `rledger check` (#2929, #2935):
/// `load`, `load-file`, `validate` and `validate-file` must report exactly the
/// diagnostics `rustledger/tests/ffi_check_parity_test.rs` pins `check` to:
/// code, severity, file, line and message, on the WIT `error` record itself
/// (4.0.0 carries `code` and `filename`).
#[cfg(test)]
mod check_parity {
    include!("../../rustledger/tests/ffi_check_parity/cases.rs");

    use super::{out, wit};

    /// Code, severity, file, line, column, message.
    type Row = (
        Option<String>,
        String,
        Option<String>,
        Option<u32>,
        Option<u32>,
        String,
    );

    fn write_case(case: &CheckParityCase) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, text) in case.files {
            std::fs::write(dir.path().join(path), text).expect("write");
        }
        let entry = dir
            .path()
            .join(case.entry)
            .to_str()
            .expect("utf-8 path")
            .to_string();
        (dir, entry)
    }

    /// `errors` as compared rows, each file relative to `dir` when it is in
    /// it.
    fn rows(errors: &[wit::Error], dir: Option<&std::path::Path>) -> Vec<Row> {
        let mut rows: Vec<Row> = errors
            .iter()
            .map(|e| {
                let file = e.filename.as_ref().map(|f| {
                    dir.and_then(|dir| std::path::Path::new(f).strip_prefix(dir).ok())
                        .map_or_else(|| f.clone(), |p| p.display().to_string())
                });
                (
                    e.code.clone(),
                    e.severity.clone(),
                    file,
                    e.line,
                    e.column,
                    e.message.clone(),
                )
            })
            .collect();
        rows.sort();
        rows
    }

    /// `case`'s diagnostics as rows, the entry file named `entry_as` (the
    /// name a source-text surface gives it).
    fn expected(case: &CheckParityCase, entry_as: &str) -> Vec<Row> {
        let mut rows: Vec<Row> = case
            .diagnostics
            .iter()
            .map(|d| {
                (
                    Some(d.code.to_string()),
                    d.severity.to_string(),
                    d.file
                        .map(|f| if f == case.entry { entry_as } else { f }.to_string()),
                    d.line,
                    d.column,
                    d.message.to_string(),
                )
            })
            .collect();
        rows.sort();
        rows
    }

    /// The counts `validate` and `validate-file` give every case: invalid,
    /// no parse error (an option diagnostic is not one, #2929), and every
    /// other diagnostic a validate-phase one.
    fn assert_counts(case: &CheckParityCase, surface: &str, result: &out::ValidateResult) {
        assert!(!result.valid, "{} via {surface}", case.name);
        assert_eq!(
            (result.parse_error_count, result.validate_error_count),
            case.counts(),
            "{} via {surface}",
            case.name
        );
    }

    #[test]
    fn test_file_surfaces_report_what_check_reports() {
        for case in CHECK_PARITY_CASES {
            let (dir, entry) = write_case(case);
            let want = expected(case, case.entry);

            let loaded = super::load_file(&entry, false, &[], false);
            assert_eq!(
                rows(&loaded.errors, Some(dir.path())),
                want,
                "{} via load-file",
                case.name
            );

            let validated = super::validate_file(&entry);
            assert_eq!(
                rows(&validated.errors, Some(dir.path())),
                want,
                "{} via validate-file",
                case.name
            );
            assert_counts(case, "validate-file", &validated);
        }
    }

    #[test]
    fn test_source_surfaces_report_what_check_reports() {
        for case in CHECK_PARITY_CASES.iter().filter(|c| c.is_single_file()) {
            let source = case.entry_text();

            // `load` names the source as the embedder does.
            let loaded = super::load(source, "main.beancount", false);
            assert_eq!(
                rows(&loaded.errors, None),
                expected(case, "main.beancount"),
                "{} via load",
                case.name
            );

            // `validate` has no name for it but the loader's.
            let validated = super::validate(source);
            assert_eq!(
                rows(&validated.errors, None),
                expected(case, super::SOURCE_NAME),
                "{} via validate",
                case.name
            );
            assert_counts(case, "validate", &validated);
        }
    }

    /// `check_commodity`'s finding for a currency the fixture never declares:
    /// the evidence a host plugin ran. Nothing else reports it, where a bare
    /// `HOOL` was also in the fixture's E2005 message.
    const HOOL_UNDECLARED: &str = "Missing Commodity directive for 'HOOL'";

    /// The host's plugins still run when the ledger has option diagnostics
    /// (and validation findings): neither is among the errors they are gated
    /// on (#2929).
    #[test]
    fn test_host_plugins_run_over_option_diagnostics() {
        let case = &CHECK_PARITY_CASES[0];
        let (_dir, entry) = write_case(case);
        let plugins = ["check_commodity".to_string()];
        let ran = |errors: &[wit::Error]| {
            errors
                .iter()
                .filter(|e| e.message.starts_with(HOOL_UNDECLARED))
                .count()
                == 1
        };

        let loaded = super::load_file(&entry, false, &plugins, false);
        assert!(ran(&loaded.errors), "load-file: {:?}", loaded.errors);
        let session = super::SessionState::from_file(&entry, false, &plugins);
        let info = session.info();
        assert!(ran(&info.errors), "session.from-file: {:?}", info.errors);
        // The option diagnostics are listed after them, once.
        assert_eq!(
            info.errors
                .iter()
                .filter(|e| e.message.starts_with("Invalid value \"fifo\""))
                .count(),
            1,
            "{:?}",
            info.errors
        );
    }

    /// A ledger plugin's warning no longer stops the host's plugins (#2929):
    /// the gate counted any entry, so a `rename_accounts` notice skipped
    /// every plugin the host asked for.
    #[test]
    fn test_host_plugins_run_over_a_ledger_plugins_warning() {
        const USD_UNDECLARED: &str = "Missing Commodity directive for 'USD'";
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.beancount");
        std::fs::write(
            &path,
            "plugin \"rename_accounts\" \"{'Expenses:Nothing': 'Expenses:$1'}\"\n\
             2024-01-01 open Assets:Cash\n2024-01-01 open Income:Salary\n\
             2024-01-02 * \"pay\"\n  Assets:Cash  100 USD\n  Income:Salary\n",
        )
        .expect("write");
        let entry = path.to_str().expect("utf-8");
        let plugins = ["check_commodity".to_string()];
        let ran =
            |errors: &[wit::Error]| errors.iter().any(|e| e.message.starts_with(USD_UNDECLARED));

        let loaded = super::load_file(entry, false, &plugins, false);
        assert!(
            loaded
                .errors
                .iter()
                .any(|e| e.severity == "warning" && e.message.contains("rename_accounts")),
            "the fixture's ledger plugin must warn: {:?}",
            loaded.errors
        );
        assert!(
            ran(&loaded.errors),
            "the host's plugin must run over a warning: {:?}",
            loaded.errors
        );
        let session = super::SessionState::from_file(entry, false, &plugins);
        assert!(ran(&session.info().errors), "{:?}", session.info().errors);
        // And a warning alone does not make the ledger invalid.
        let validated = super::validate_file(entry);
        assert!(validated.valid, "{:?}", validated.errors);
    }

    /// A finding on a directive a plugin made carries a span in the plugin's
    /// placeholder location, not in the source text, so it maps to no line
    /// of the text, as WASM reads it (#2935). The span used to be mapped to
    /// whatever line of the source its offset fell on.
    #[test]
    fn test_refused_balance_points_to_plugin_line() {
        const SOURCE: &str = "plugin \"beancount.plugins.check_closing\"\n\
             2024-01-01 open Assets:A\n\
             2024-01-01 open Income:X\n\
             2024-01-02 * \"x\"\n  Assets:A  10 USD\n    closing: TRUE\n  Income:X\n";
        let validated = super::validate(SOURCE);
        let error = validated
            .errors
            .iter()
            .find(|e| e.code.as_deref() == Some("PLUGIN_WRITE"))
            .unwrap();
        assert_eq!(error.line, Some(1));
        assert!(
            !validated
                .errors
                .iter()
                .any(|e| e.code.as_deref() == Some("E2001"))
        );
    }

    /// Every query surface lists a rejected `booking_method` as the refusal
    /// that says why it does not answer, once, and not its plain E7002
    /// (#2911, #2929); `load` and `info()` list the plain E7002 and no
    /// refusal.
    #[test]
    fn test_query_surfaces_list_the_booking_method_refusal() {
        const SOURCE: &str = "option \"booking_method\" \"fifo\"\n\
             2024-01-01 open Assets:Cash\n2024-01-01 open Income:Salary\n\
             2024-01-02 * \"pay\"\n  Assets:Cash  100 USD\n  Income:Salary\n";
        const QUERY: &str = "SELECT narration";
        let listed = |errors: &[wit::Error]| {
            (
                errors
                    .iter()
                    .filter(|e| e.message.starts_with("Invalid value \"fifo\""))
                    .count(),
                errors
                    .iter()
                    .filter(|e| e.message.contains("\"fifo\" is not a booking method"))
                    .count(),
            )
        };
        let refused = |surface: &str, result: &out::QueryResult| {
            assert!(result.rows.is_empty(), "{surface}: {result:?}");
            assert_eq!(listed(&result.errors), (0, 1), "{surface}: {result:?}");
            let refusal = result
                .errors
                .iter()
                .find(|e| e.message.contains("is not a booking method"))
                .expect("the refusal");
            assert_eq!(refusal.line, Some(1), "at the option's line: {refusal:?}");
            // As `query_refusal_error` gives it: not "parse", which would
            // read as a parse error of a ledger that parsed.
            assert_eq!(refusal.phase, "validate", "{refusal:?}");
            assert_eq!(refusal.code.as_deref(), Some("E7002"), "{refusal:?}");
        };

        refused("query", &super::query(SOURCE, QUERY));
        let session = super::SessionState::from_source(SOURCE);
        refused("session.query (source)", &session.query(QUERY));
        assert_eq!(listed(&session.info().errors), (1, 0), "info()");
        let batch = super::batch(SOURCE, &[QUERY.to_string()]);
        refused("batch", &batch.queries[0]);
        assert_eq!(batch.queries[0].errors[0].message, super::BATCH_REFUSED);
        // In the file a batch names its entries and load errors, `<stdin>`,
        // not the loader's `<string>`.
        let named = |result: &out::QueryResult| {
            result
                .errors
                .iter()
                .filter_map(|e| e.filename.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            named(&batch.queries[0]),
            vec![super::STDIN_NAME.to_string()],
            "batch: {:?}",
            batch.queries[0]
        );
        assert_eq!(
            named(&session.query(QUERY)),
            vec![super::STDIN_NAME.to_string()],
            "session.query (source)"
        );
        assert_eq!(listed(&batch.load.errors), (1, 0), "batch load");
        assert_eq!(
            listed(&super::load(SOURCE, "x", false).errors),
            (1, 0),
            "load"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.beancount");
        std::fs::write(&path, SOURCE).expect("write");
        let path = path.to_str().expect("utf-8");
        refused("query-file", &super::query_file(path, QUERY));
        let session = super::SessionState::from_file(path, false, &[]);
        refused("session.query (file)", &session.query(QUERY));
        assert_eq!(listed(&session.info().errors), (1, 0), "info() (file)");
        let batch = super::batch_file(path, &[QUERY.to_string()]);
        refused("batch-file", &batch.queries[0]);
        assert_eq!(listed(&batch.load.errors), (1, 0), "batch-file load");
    }

    /// A Python plugin the component does not run (E8005 in a build without
    /// the runtime, E8004 when named by module): the findings stay, the E1001
    /// for each account the plugin might have opened among them, as
    /// `rledger check` reports them beside its plugin error. Neither skips
    /// nor demotes validation over an unrun plugin, so the FFI does not
    /// either (review of #2946).
    #[test]
    fn test_an_unrun_python_plugin_keeps_the_findings_as_check_does() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("main.beancount");
        std::fs::write(
            &path,
            "plugin \"my_plugins.opener\"\n\n2024-01-02 * \"x\"\n  Assets:A  10 USD\n  Income:X\n",
        )
        .expect("write");
        let entry = path.to_str().expect("utf-8");
        for (surface, errors) in [
            (
                "load-file",
                super::load_file(entry, false, &[], false).errors,
            ),
            ("validate-file", super::validate_file(entry).errors),
        ] {
            let codes: Vec<(Option<&str>, Option<u32>)> =
                errors.iter().map(|e| (e.code.as_deref(), e.line)).collect();
            assert!(
                codes.contains(&(Some("E8005"), Some(1)))
                    || codes.contains(&(Some("E8004"), Some(1))),
                "{surface}: the plugin error: {errors:?}"
            );
            assert_eq!(
                codes
                    .iter()
                    .filter(|c| **c == (Some("E1001"), Some(3)))
                    .count(),
                2,
                "{surface}: both findings, at their line: {errors:?}"
            );
        }
    }

    /// A plugin the host asks for reports its errors as the same plugin
    /// declared in the ledger does, so as `rledger check` does: code
    /// `PLUGIN`, its severity, at the file and line it named (review of
    /// #2946). They came back as a bare message with no code, file, line or
    /// severity.
    ///
    /// Each file name holds a tab, which the escaping of a name a plugin
    /// claims would rewrite: the error names the file as the load's source
    /// map holds it, so `apply_plugins` must be handed that map, not an empty
    /// one.
    #[test]
    fn test_host_requested_plugin_errors_match_ledger_declared_ones() {
        // Line 1 is the `plugin` line in one, a comment in the other, so the
        // posting is on the same line in both.
        const BODY: &str = "2024-01-01 open Assets:A\n\
             2024-01-01 open Assets:A:B\n\
             2024-01-01 open Income:X\n\
             2024-01-02 * \"x\"\n  Assets:A  10 USD\n  Income:X\n";
        let dir = tempfile::tempdir().expect("tempdir");
        let declared = dir.path().join("declared\tledger.beancount");
        std::fs::write(
            &declared,
            format!("plugin \"beancount.plugins.leafonly\"\n{BODY}"),
        )
        .expect("write");
        let requested = dir.path().join("requested\tledger.beancount");
        std::fs::write(&requested, format!("; the host asks for leafonly\n{BODY}")).expect("write");
        let plugin_rows = |errors: Vec<wit::Error>, file: &std::path::Path| -> Vec<Row> {
            errors
                .into_iter()
                .filter(|e| e.code.as_deref() == Some("PLUGIN"))
                .map(|e| {
                    assert_eq!(
                        e.filename.as_deref(),
                        file.to_str(),
                        "the plugin error names its file: {e:?}"
                    );
                    (e.code, e.severity, None, e.line, e.column, e.message)
                })
                .collect()
        };

        let by_ledger = plugin_rows(
            super::load_file(declared.to_str().expect("utf-8"), false, &[], false).errors,
            &declared,
        );
        assert!(
            !by_ledger.is_empty(),
            "leafonly reports the non-leaf posting"
        );
        assert_eq!(
            by_ledger[0].3,
            Some(2),
            "at the non-leaf account's open, as check: {by_ledger:?}"
        );
        let host = ["leafonly".to_string()];
        let by_host = plugin_rows(
            super::load_file(requested.to_str().expect("utf-8"), false, &host, false).errors,
            &requested,
        );
        assert_eq!(by_host, by_ledger, "load-file");
        let session =
            super::SessionState::from_file(requested.to_str().expect("utf-8"), false, &host);
        assert_eq!(
            plugin_rows(session.info().errors, &requested),
            by_ledger,
            "session.from-file"
        );
    }
}

/// The FFI side of the drift guard for what a query lists about the ledger's
/// options (#2911, #2929): `query`, `session.query`, `query-file` and a file
/// session's `query` list exactly the errors of
/// `rustledger-loader/tests/query_option_errors/cases.rs`, as the canonical
/// `Ledger::query_option_errors` and every WASM query surface do.
#[cfg(test)]
mod query_option_parity {
    include!("../../rustledger-loader/tests/query_option_errors/cases.rs");

    use super::{out, wit};

    /// Code, message, file, line.
    type Row = (String, String, Option<String>, Option<u32>);

    /// `result`'s errors as rows, `dir` (and its separator) taken off the
    /// front of each file and out of each message.
    fn rows(result: &out::QueryResult, dir: Option<&std::path::Path>) -> Vec<Row> {
        let prefix = dir.map(|d| format!("{}/", d.display()));
        let strip = |text: &str| match &prefix {
            Some(prefix) => text.replace(prefix.as_str(), ""),
            None => text.to_string(),
        };
        result
            .errors
            .iter()
            .map(|e: &wit::Error| {
                (
                    e.code.clone().unwrap_or_default(),
                    strip(&e.message),
                    e.filename.as_deref().map(strip),
                    e.line,
                )
            })
            .collect()
    }

    /// `result` lists exactly `want`, in order, and answers or refuses as
    /// `case` says.
    fn check(
        case: &QueryOptionCase,
        surface: &str,
        result: &out::QueryResult,
        dir: Option<&std::path::Path>,
        want: &[Row],
    ) {
        assert_eq!(rows(result, dir), want, "{} via {surface}", case.name);
        assert_eq!(
            !result.rows.is_empty(),
            case.answers,
            "{} via {surface}: {result:?}",
            case.name
        );
    }

    #[test]
    fn test_query_surfaces_list_the_shared_option_errors() {
        for case in QUERY_OPTION_CASES {
            if case.is_single_file() {
                let text = case.entry_text();
                let result = super::query(text, QUERY);
                let want = case.expected(Some(super::SOURCE_NAME), super::SOURCE_NAME);
                check(case, "query", &result, None, &want);
                let result = super::SessionState::from_source(text).query(QUERY);
                let want = case.expected(Some(super::STDIN_NAME), super::SOURCE_NAME);
                check(case, "session.query (source)", &result, None, &want);
            }

            let dir = tempfile::tempdir().expect("tempdir");
            for (path, text) in case.files {
                std::fs::write(dir.path().join(path), text).expect("write");
            }
            let entry = dir.path().join(MAIN);
            let entry = entry.to_str().expect("utf-8");
            let want = case.expected(Some(MAIN), MAIN);
            let result = super::query_file(entry, QUERY);
            check(case, "query-file", &result, Some(dir.path()), &want);
            let result = super::SessionState::from_file(entry, false, &[]).query(QUERY);
            check(
                case,
                "session.query (file)",
                &result,
                Some(dir.path()),
                &want,
            );
        }
    }
}

/// The FFI side of the drift guard for which findings every diagnostic
/// surface reports (#2937): `validate`, `load`, `validate-file` and
/// `load-file` report exactly what `rledger check`, WASM and the LSP report on
/// the same ledgers, matched on code, line and message.
#[cfg(test)]
mod surface_agreement {
    include!("../../rustledger-loader/tests/surface_agreement/cases.rs");

    use super::wit;

    fn check(case: &SurfaceCase, surface: &str, errors: &[wit::Error]) {
        let mut got: Vec<(u32, Option<&str>, &str)> = errors
            .iter()
            .map(|e| {
                (
                    e.line.unwrap_or_default(),
                    e.code.as_deref(),
                    e.message.as_str(),
                )
            })
            .collect();
        got.sort_unstable();
        let mut want: Vec<&Finding> = case.findings.iter().collect();
        want.sort_by_key(|f| f.line);
        let context = format!("{} via {surface}: {got:?}", case.name);
        assert_eq!(got.len(), want.len(), "{context}");
        for ((line, code, message), finding) in got.iter().zip(&want) {
            assert_eq!(*line, finding.line, "{context}");
            assert_eq!(*code, Some(finding.code), "{context}");
            assert!(message.starts_with(finding.message), "{context}");
        }
    }

    #[test]
    fn validate_and_load_report_the_shared_findings() {
        for case in SURFACE_CASES {
            let validated = super::validate(case.source);
            check(case, "validate", &validated.errors);
            assert_eq!(validated.valid, case.findings.is_empty(), "{}", case.name);
            for expand_pads in [false, true] {
                let loaded = super::load(case.source, "ledger.beancount", expand_pads);
                check(case, "load", &loaded.errors);
            }
        }
    }

    /// The file surfaces validate through the canonical pipeline (#2935), so
    /// they too must leave out the advisory-only `E1004` and set a refused
    /// transaction aside (#2937).
    #[test]
    fn validate_file_and_load_file_report_the_shared_findings() {
        for case in SURFACE_CASES {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("ledger.beancount");
            std::fs::write(&path, case.source).expect("write");
            let path = path.to_str().expect("utf-8 path");
            let validated = super::validate_file(path);
            check(case, "validate-file", &validated.errors);
            assert_eq!(validated.valid, case.findings.is_empty(), "{}", case.name);
            let loaded = super::load_file(path, false, &[], false);
            check(case, "load-file", &loaded.errors);
        }
    }
}

#[cfg(test)]
mod snapshot_regressions {
    use super::{SessionState, load, load_file, wit};

    const TRADE: &str = r#"2024-01-01 open Assets:A BTC "FIFO"
2024-01-01 open Assets:Cash EUR
2024-01-01 open Income:Gain EUR
2025-01-01T10:00:00Z * "Buy"
  event_id: "purchase"
  Assets:A 1 BTC {10 EUR}
  Assets:Cash
2025-01-02T10:00:00Z * "Sell"
  Assets:A -1 BTC {} @ 100 EUR
  Assets:Cash 100 EUR
  Income:Gain
"#;

    #[test]
    fn rebook_a_correction_before_checking_the_balance() {
        let mut v = load(TRADE, "book.bean", false);
        let wit::Directive::Transaction(tx) = &mut v.entries[3] else {
            panic!("purchase")
        };
        tx.postings[0].cost.as_mut().unwrap().number = Some(wit::CostNumber::PerUnit("15".into()));
        let edited = SessionState::from_entries_with_options(&v.entries, v.options.clone());
        assert!(
            edited.info().errors.is_empty(),
            "{:?}",
            edited.info().errors
        );
        let text = edited.format().unwrap();
        assert!(
            text.contains("-85 EUR") && text.contains("-15 EUR"),
            "{text}"
        );
        let wit::Directive::Transaction(tx) = &mut v.entries[3] else {
            panic!("purchase")
        };
        tx.postings[1].units.as_mut().unwrap().number = "-12".into();
        let invalid = SessionState::from_entries_with_options(&v.entries, v.options);
        assert!(invalid.info().entries.is_empty());
        assert!(
            invalid
                .info()
                .errors
                .iter()
                .any(|e| e.code.as_deref() == Some("E3001"))
        );
    }

    #[test]
    fn invalid_or_shared_roots_block_all_snapshots() {
        for root in ["invalid", "Assets"] {
            let mut v = load(TRADE, "book.bean", false);
            v.options.name_income = root.into();
            let text = format!("option \"name_income\" \"{root}\"\n{TRADE}");
            for session in [
                SessionState::from_source(&text),
                SessionState::from_entries_with_options(&v.entries, v.options),
            ] {
                let info = session.info();
                assert!(info.entries.is_empty() && session.format().is_err());
                assert!(session.query("BALANCES").rows.is_empty());
                assert_eq!(
                    info.errors
                        .iter()
                        .filter(|e| e.code.as_deref() == Some("E7008"))
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn host_checks_run_once_even_after_a_journal_finding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("checks.bean");
        let text = format!("plugin \"check_commodity\"\n{TRADE}");
        std::fs::write(&path, &text).unwrap();
        let file = path.to_str().unwrap();
        let count = load(&text, file, false).errors.len();
        assert!(count > 0);
        let repeated = vec!["check_commodity".into(), "check_commodity".into()];
        let session = SessionState::from_file(file, false, &repeated);
        let v = session.info();
        assert_eq!(v.errors.len(), count);
        assert_eq!(load_file(file, false, &repeated, false).errors.len(), count);
        let replay = SessionState::from_entries_with_options(&v.entries, v.options);
        assert_eq!(replay.info().errors.len(), count);
        let write = vec!["implicit_prices".into()];
        for bad in [
            load_file(file, false, &write, false),
            SessionState::from_file(file, false, &write).info(),
        ] {
            assert!(bad.entries.is_empty());
            assert!(
                bad.errors
                    .iter()
                    .any(|e| e.code.as_deref() == Some("PLUGIN_WRITE"))
            );
        }
    }

    #[test]
    fn typed_prices_cannot_reverse_a_cash_flow() {
        let mut v = load(
            "2024-01-01 open Assets:A BTC\n2024-01-01 open Assets:Cash EUR\n2025-01-01 * \"exchange\"\n  Assets:A 3 BTC @ 20 EUR\n  Assets:Cash\n",
            "book.bean",
            false,
        );
        let wit::Directive::Transaction(tx) = &mut v.entries[2] else {
            panic!("expected exchange")
        };
        tx.postings[0].price.as_mut().unwrap().number = "-20".into();
        let z = SessionState::from_entries_with_options(&v.entries, v.options);
        assert!(z.info().entries.is_empty() && z.query("BALANCES").rows.is_empty());
        assert!(
            z.info()
                .errors
                .iter()
                .any(|e| e.message.contains("negative prices"))
        );
    }

    #[test]
    fn conflicting_accounts_keep_their_diagnostics_without_exposing_entries() {
        for (extra, code) in [
            ("2025-02-01 open Assets:A BTC", "E1002"),
            (
                "2025-02-01 close Assets:A\n2025-02-02 close Assets:A",
                "E1003",
            ),
        ] {
            let source = format!("{TRADE}{extra}\n");
            let direct = load(&source, "book.bean", false);
            let session = SessionState::from_source(&source);
            for result in [direct, session.info()] {
                assert!(result.entries.is_empty());
                assert_eq!(
                    result
                        .errors
                        .iter()
                        .filter(|e| e.code.as_deref() == Some(code))
                        .count(),
                    1
                );
            }
            assert!(session.query("BALANCES").rows.is_empty());
        }
    }

    #[test]
    fn failed_balance_allows_diagnosis_but_blocks_reports() {
        let source = format!("{TRADE}2025-01-03 balance Assets:A 1 BTC\n");
        let s = SessionState::from_source(&source);
        let v = s.info();
        let typed = SessionState::from_entries_with_options(&v.entries, v.options);
        for state in [s, typed] {
            assert!(!state.query("BALANCES").rows.is_empty());
            assert!(
                state
                    .returns(&["Assets:A".into()], &[], "EUR", "2025-01-03")
                    .err()
                    .unwrap()
                    .contains("E2001")
            );
            assert!(
                state
                    .budget("2025-01-01", "2025-02-01", false, "")
                    .err()
                    .unwrap()
                    .contains("E2001")
            );
            assert!(
                state
                    .clamp("2025-01-01", "2025-02-01")
                    .err()
                    .unwrap()
                    .contains("E2001")
            );
        }
    }

    #[test]
    fn host_checks_distinguish_runtimes_and_coalesce_native_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("book.bean");
        let file = path.to_str().unwrap();
        std::fs::write(&path, format!("plugin \"python:implicit_prices\"\n{TRADE}")).unwrap();
        let names = ["implicit_prices".to_string()];
        for result in [
            load_file(file, false, &names, false),
            SessionState::from_file(file, false, &names).info(),
        ] {
            assert!(
                result
                    .errors
                    .iter()
                    .any(|e| e.code.as_deref() == Some("PLUGIN_WRITE"))
            );
            assert!(result.entries.is_empty());
            assert_eq!(result.options.checks.len(), 2);
        }
        let src = format!("plugin \"beancount.plugins.check_commodity\"\n{TRADE}");
        std::fs::write(&path, &src).unwrap();
        let single = load(&src, "test.bean", false);
        assert!(!single.errors.is_empty());
        let state = SessionState::from_file(file, false, &["check_commodity".into()]);
        let v = state.info();
        assert_eq!(v.errors.len(), single.errors.len());
        assert_eq!(v.options.checks.len(), 1);
        assert_eq!(
            SessionState::from_entries_with_options(&v.entries, v.options)
                .info()
                .errors
                .len(),
            single.errors.len()
        );
    }
}

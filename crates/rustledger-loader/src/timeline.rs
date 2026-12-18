//! Normalize event times and expand asynchronous transfers before validation.
//! Journal metadata carries the original source precision through every codec.

use crate::{LoadResult, ProcessError, SourceMap};
use rustledger_booking::BookingEngine;
use rustledger_core::{
    Account, CostSpec, Directive, ExecutionKey, IncompleteAmount, MetaValue, Moment, Number, Open,
    Posting, Spanned, Transaction,
    format::{FormatConfig, format_directives},
};
use std::collections::{BTreeMap, HashMap, HashSet};

type Entry = Spanned<Directive>;

pub(crate) fn issue(d: &Entry, sources: &SourceMap, msg: impl std::fmt::Display) -> ProcessError {
    let mut diagnostic = crate::LedgerError::error("BOOK", msg.to_string())
        .with_source_span((d.span.start(), d.span.end()), d.file_id);
    diagnostic.mark_booking_refusal();
    diagnostic.location = sources.locate(d.file_id, d.span.start());
    failure(d.value.date(), diagnostic)
}

pub(crate) fn failure(fallback: impl ToString, diagnostic: crate::LedgerError) -> ProcessError {
    let place = diagnostic.location.as_ref().map_or_else(
        || fallback.to_string(),
        |v| format!("{}:{}", v.file.display(), v.line),
    );
    ProcessError::Timeline {
        place,
        diagnostic: Box::new(diagnostic),
        earlier: Vec::new(),
    }
}

fn string(tx: &Transaction, key: &str) -> Option<String> {
    match tx.meta.get(key) {
        Some(MetaValue::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn event_id(d: &Directive) -> Result<String, String> {
    match d.meta().get("event_id") {
        Some(MetaValue::String(id)) if !id.trim().is_empty() => Ok(id.clone()),
        Some(_) => Err("event_id needs a nonempty string".into()),
        None => {
            if let Some(MetaValue::String(id)) = d.meta().get("transfer_id") {
                return Ok(format!("xfer-{id}"));
            }
            // Bootstrap identity from the entry, never its position in a file.
            // PRINT persists it. Keep the explicit ID on all subsequent edits.
            let text = format_directives([d], &FormatConfig::default());
            Ok(format!("evt-{}", blake3::hash(text.as_bytes()).to_hex()))
        }
    }
}

/// Check the clock and identity fields on one proposed directive.
/// Cross-entry ties, uniqueness and settlement require the full loader.
///
/// # Errors
/// Returns the same field and date errors as journal booking.
pub fn validate_entry_execution(d: &Directive) -> Result<(), String> {
    validate_execution_fields(d)?;
    if d.meta().contains_key("event_id") {
        event_id(d)?;
    }
    if rustledger_core::has_execution(d.meta()) {
        ExecutionKey::read(d)?;
        source_moment(d)?;
    }
    Ok(())
}

fn source_moment(d: &Directive) -> Result<Moment, String> {
    let moment = d.moment()?;
    // Only the source date is constrained. A projected report's day may
    // differ from both UTC and the source offset's day.
    if moment.utc_date() != d.date()
        && let Some(MetaValue::String(raw)) = d.meta().get("executed_at")
        && raw.get(..10) != Some(&d.date().to_string())
    {
        return Err("executed_at disagrees with the journal date".into());
    }
    Ok(moment)
}

fn normalize(d: &mut Directive, ids: &mut HashSet<String>) -> Result<(), String> {
    let moment = source_moment(d)?;
    let id = event_id(d)?;
    if !ids.insert(id.clone()) {
        return Err(format!(
            "duplicate event_id {id:?}. Give distinct fills distinct event_id values"
        ));
    }
    let (meta, date) = match d {
        Directive::Transaction(tx) => (&mut tx.meta, &mut tx.date),
        Directive::Price(p) => (&mut p.meta, &mut p.date),
        _ => return Ok(()),
    };
    *date = moment.utc_date();
    meta.insert("event_id", MetaValue::String(id));
    if let Directive::Transaction(tx) = d {
        tx.refresh_execution()?;
    }
    Ok(())
}

#[derive(Debug)]
enum Leg {
    Send,
    Receive(String),
    Replay,
}

fn validate_execution_fields(d: &Directive) -> Result<(), String> {
    let has_fields = |m: &rustledger_core::Metadata| {
        rustledger_core::has_execution(m) || m.contains_key("event_id")
    };
    let replay_field = |key: &str| {
        matches!(
            key,
            "lot_check"
                | "transfer_key"
                | "transfer_via"
                | "transfer_source"
                | "transfer_destination"
                | "transfer_receipt"
                | "transfer_received"
                | "transfer_pending"
                | "transfer_return"
                | "inferred_transfer_lots"
        )
    };
    let transfer_fields = |m: &rustledger_core::Metadata| {
        m.keys().any(|key| {
            replay_field(key.as_str())
                || matches!(key.as_str(), "transfer_id" | "received" | "returned_at")
        })
    };
    match d {
        Directive::Transaction(tx) if tx.postings.iter().any(|p| transfer_fields(&p.meta)) => {
            Err("transfer fields belong on the transaction header, not a posting".into())
        }
        Directive::Transaction(tx) if tx.postings.iter().any(|p| has_fields(&p.meta)) => {
            Err("execution fields belong on the transaction header, not a posting".into())
        }
        Directive::Transaction(tx) if tx.meta.contains_key("transfer_id") => {
            if let Some(key) = tx.meta.keys().find(|k| replay_field(k.as_str())) {
                return Err(format!("cannot combine {key} and transfer_id"));
            }
            // The booking engine writes these hints when it resolves a lot.
            // Accepting them here would change the selector on PRINT/reload.
            for posting in &tx.postings {
                if let Some(key) = posting.meta.keys().find(|k| {
                    matches!(
                        k.as_str(),
                        "selector_number"
                            | "selector_total"
                            | "selector_currency"
                            | "selector_date"
                            | "selector_label"
                            | "selector_empty"
                            | "inferred_lot"
                            | "inferred_units"
                            | "inferred_currency"
                            | "inferred_extra"
                            | "inferred_date"
                            | "source_cost_date"
                    )
                }) {
                    return Err(format!("cannot combine {key} and transfer_id"));
                }
            }
            Ok(())
        }
        Directive::Transaction(_) => Ok(()),
        _ if transfer_fields(d.meta()) => {
            Err("transfer fields require a transaction header".into())
        }
        Directive::Price(_) => Ok(()),
        _ if has_fields(d.meta()) => Err("execution fields require a transaction or price".into()),
        _ => Ok(()),
    }
}

// A direct movement is both a withdrawal and a receipt. Promoting every
// such transaction ahead of ordinary fills would also move it ahead of a
// purchase funding it. Only defer withdrawals of the incoming asset.
pub(crate) fn order_receipts<T>(entries: &mut [T], entry: impl Fn(&T) -> &Entry) {
    let instant = |d: &Entry| match &d.value {
        // Quotes can sort between a receipt and its withdrawal.
        Directive::Transaction(_) | Directive::Price(_) => match d.value.moment().ok()? {
            Moment::Instant(t) => Some(t),
            Moment::Date(_) => None,
        },
        _ => None,
    };
    let direct = |d: &Entry| {
        d.value.meta().contains_key("transfer_key") && !d.value.meta().contains_key("transfer_via")
    };
    let mut i = 0;
    while i < entries.len() {
        let d = entry(&entries[i]);
        if direct(d)
            && let Some(t) = instant(d)
        {
            let mut start = i;
            while start > 0 && instant(entry(&entries[start - 1])) == Some(t) {
                start -= 1;
            }
            i += 1;
            while i < entries.len() && instant(entry(&entries[i])) == Some(t) {
                i += 1;
            }
            if i - start > 1 {
                order_group(&mut entries[start..i], &entry);
            }
        } else {
            i += 1;
        }
    }
}

fn order_group<T>(group: &mut [T], entry: &impl Fn(&T) -> &Entry) {
    use std::collections::BTreeSet;
    let mut incoming = HashMap::new();
    for (i, d) in group.iter().enumerate() {
        if let Directive::Transaction(tx) = &entry(d).value
            && tx.meta.contains_key("transfer_key")
            && !tx.meta.contains_key("transfer_via")
            && let Some(p) = tx.postings.get(1)
            && let Some(units) = p.amount()
        {
            incoming
                .entry(&p.account)
                .or_insert_with(Vec::new)
                .push((i, units.currency.as_str()));
        }
    }
    // Stable topological order, using the canonical sequence/IDs for every
    // ready entry. In a circular exchange break the tie between movements
    // by their original keys and let booking enforce the funding constraint.
    let mut after = vec![Vec::new(); group.len()];
    let mut waiting = vec![0usize; group.len()];
    let mut ready = BTreeSet::new();
    for (i, d) in group.iter().enumerate() {
        if let Directive::Transaction(tx) = &entry(d).value {
            // Resolve elisions on a copy, using the same exact interpolation
            // as booking. A positive inferred fill may fund the transfer.
            let inferred = if tx.postings.iter().any(|p| p.amount().is_none()) {
                rustledger_booking::interpolate(tx).ok()
            } else {
                None
            };
            let ordered = inferred.as_ref().map_or(tx, |result| &result.transaction);
            for p in &ordered.postings {
                // Only booking can infer a missing commodity from inventory.
                // Wait for all possible receipts without inventing a currency.
                if let Some(deposits) = incoming.get(&p.account)
                    && let Some(units) = &p.units
                    && units.number().is_some_and(|n| n.is_sign_negative())
                {
                    for &(j, asset) in deposits {
                        if i != j && units.currency().is_none_or(|c| c == asset) {
                            after[j].push(i);
                            waiting[i] += 1;
                        }
                    }
                }
            }
        }
        if waiting[i] == 0 {
            ready.insert(i);
        }
    }
    let mut rank = vec![usize::MAX; group.len()];
    for next in 0..group.len() {
        let Some(i) = ready
            .pop_first()
            .or_else(|| (0..group.len()).find(|&j| rank[j] == usize::MAX && !after[j].is_empty()))
        else {
            return;
        };
        rank[i] = next;
        for &j in &after[i] {
            waiting[j] -= 1;
            if waiting[j] == 0 && rank[j] == usize::MAX {
                ready.insert(j);
            }
        }
    }
    for i in 0..group.len() {
        while rank[i] != i {
            let j = rank[i];
            group.swap(i, j);
            rank.swap(i, j);
        }
    }
}

// A host may submit the expanded balance view. Keep the pad instruction
// and discard a generated row only if the engine reproduces the entire
// transaction. A changed or duplicated adjustment must not disappear.
fn restore_pads(raw: &mut LoadResult) -> Result<(), ProcessError> {
    let expanded = |d: &Entry| matches!(&d.value, Directive::Transaction(tx) if rustledger_booking::is_synthesized_pad(tx));
    if !raw.directives.iter().any(expanded) {
        return Ok(());
    }
    let plan = rustledger_booking::process_pads_by_ref(
        raw.directives
            .iter()
            .filter(|d| !expanded(d))
            .map(|d| &d.value),
        raw.options.padding(),
    );
    let mut expected = HashMap::new();
    for tx in plan.padding_transactions {
        let key = (
            tx.date,
            tx.postings[0].account.clone(),
            tx.narration.clone(),
        );
        expected.insert(key, tx);
    }
    for d in raw.directives.iter().filter(|d| expanded(d)) {
        let Directive::Transaction(tx) = &d.value else {
            unreachable!()
        };
        if !tx.postings.first().is_some_and(|p| {
            expected
                .remove(&(tx.date, p.account.clone(), tx.narration.clone()))
                .as_ref()
                == Some(tx)
        }) {
            return Err(issue(
                d,
                &raw.source_map,
                "generated padding does not match the journal. Keep the pad and balance instructions only",
            ));
        }
    }
    raw.directives.retain(|d| !expanded(d));
    Ok(())
}

/// Prepare the raw journal once, before the loader sorts or validates it.
pub(crate) fn prepare(raw: &mut LoadResult) -> Result<Transfers, ProcessError> {
    restore_pads(raw)?;
    let mut corrected = HashMap::new();
    let mut ids = HashSet::new();
    let mut ties = HashMap::new();
    let mut transfers = HashSet::new();
    let mut legs = HashMap::new();
    let mut arrivals = Vec::new();
    let mut first: Option<rustledger_core::NaiveDate> = None;
    let types = raw.options.to_account_types();
    let transit = Account::new(format!("{}:Transit", types.assets));
    for d in &mut raw.directives {
        crate::validate_directive(&d.value).map_err(|e| issue(d, &raw.source_map, e))?;
        // A fresh transfer may carry a numbered selector. Check only
        // saved lots, before expansion adds any inference markers.
        if let Directive::Transaction(tx) = &mut d.value {
            for p in &tx.postings {
                if p.cost.is_some()
                    && (p.meta.contains_key("inferred_lot")
                        || p.meta.contains_key("inferred_units"))
                    && let Some(error) = crate::process::cost_errors(p, &raw.source_map).next()
                {
                    return Err(failure(tx.date, error));
                }
            }
            check_saved_lots(tx).map_err(|e| issue(d, &raw.source_map, e))?;
        }
        if !matches!(d.value, Directive::Transaction(_) | Directive::Price(_))
            || d.value.meta().is_empty()
        {
            continue;
        }
        if let Directive::Transaction(tx) = &mut d.value {
            normalize_movement(tx)
                .and_then(|()| tx.refresh_execution())
                .map_err(|e| issue(d, &raw.source_map, e))?;
        }
        let m = d.value.meta();
        let transfer = m.contains_key("transfer_id");
        let route = m.contains_key("transfer_via");
        if [
            "transfer_source",
            "transfer_destination",
            "transfer_receipt",
            "transfer_pending",
            "transfer_return",
        ]
        .iter()
        .any(|k| m.contains_key(*k))
            && !route
        {
            return Err(issue(
                d,
                &raw.source_map,
                "transfer metadata requires a linked transit route",
            ));
        }
        if let Directive::Transaction(tx) = &d.value {
            let exported = tx.meta.contains_key("transfer_key");
            if let Some(evidence) = tx.meta.get("transfer_received") {
                if !exported
                    || route
                    || rustledger_core::Transfer::settlement_moment(evidence)
                        .map_err(|e| issue(d, &raw.source_map, e))?
                        != d.value.moment().map_err(|e| issue(d, &raw.source_map, e))?
                {
                    return Err(issue(
                        d,
                        &raw.source_map,
                        "immediate receipt must match departure",
                    ));
                }
            }
            if exported {
                for p in tx.postings.iter().take(2) {
                    rustledger_core::Transfer::validate_endpoint(&p.account, &types)
                        .map_err(|e| issue(d, &raw.source_map, e))?;
                }
                for name in ["transfer_source", "transfer_destination"] {
                    if let Some(MetaValue::Account(a)) = tx.meta.get(name) {
                        rustledger_core::Transfer::validate_endpoint(a, &types)
                            .map_err(|e| issue(d, &raw.source_map, e))?;
                    }
                }
                let key = movement_key(tx).map_err(|e| issue(d, &raw.source_map, e))?;
                let event = string(tx, "event_id")
                    .ok_or_else(|| issue(d, &raw.source_map, "missing transfer event ID"))?;
                if !m.contains_key("transfer_receipt") && !transfers.insert(key.to_owned()) {
                    return Err(issue(
                        d,
                        &raw.source_map,
                        format!("duplicate transfer_id {key}"),
                    ));
                }
                legs.insert(event, Leg::Replay);
            }
        }
        if !transfer && (m.contains_key("received") || m.contains_key("returned_at")) {
            return Err(issue(
                d,
                &raw.source_map,
                "received or returned_at requires transfer_id",
            ));
        }
        if !transfer && !rustledger_core::has_execution(m) && !m.contains_key("event_id") {
            continue;
        }
        let permanent = transfer || m.contains_key("event_id");
        if let Some(key) = ExecutionKey::read(&d.value).map_err(|e| issue(d, &raw.source_map, e))? {
            // Different price pairs are independent of trades and each other.
            let market = match &d.value {
                Directive::Price(p) => Some((p.currency.clone(), p.amount.currency.clone())),
                _ => None,
            };
            if let Some(other) = ties.insert((market, key.without_id()), permanent)
                && (!permanent || !other)
            {
                return Err(issue(
                    d,
                    &raw.source_map,
                    "unresolved execution tie. Save permanent event_id values with rledger assign-ids",
                ));
            }
        }
        normalize(&mut d.value, &mut ids).map_err(|e| issue(d, &raw.source_map, e))?;
        if let Directive::Transaction(tx) = &d.value
            && let Some(MetaValue::String(id)) = tx.meta.get("event_id")
        {
            for p in &tx.postings {
                let Some(cost) = p.cost.as_deref() else {
                    continue;
                };
                let Some(rustledger_core::LotOrigin::Fill(old, index)) = cost.origin.as_deref()
                else {
                    continue;
                };
                if old.event_id() != Some(id) || Some(old) == tx.execution() {
                    continue;
                }
                let written = acquisition_date(p, cost.date);
                let key = tx
                    .execution()
                    .filter(|_| written.is_none_or(|day| tx.is_execution_day(day)));
                let day = if key.is_some() {
                    tx.date
                } else {
                    written.unwrap_or(tx.date)
                };
                corrected
                    .entry(id.clone())
                    .or_insert_with(HashMap::new)
                    .insert(*index, (key.cloned(), day));
            }
        }
        if !transfer {
            if route && !d.value.meta().contains_key("transfer_receipt") {
                let date = d.value.date();
                first = Some(first.map_or(date, |day| day.min(date)));
            }
            continue;
        }
        let Directive::Transaction(tx) = &mut d.value else {
            return Err(issue(
                d,
                &raw.source_map,
                "transfer_id is only valid on transactions",
            ));
        };
        let result = expand(tx, &transit, &types, &mut transfers, &mut legs, &mut first)
            .map_err(|e| issue(d, &raw.source_map, e))?;
        if let Some(tx) = result {
            let mut receipt = d.clone();
            receipt.value = Directive::Transaction(tx);
            normalize(&mut receipt.value, &mut ids).map_err(|e| issue(d, &raw.source_map, e))?;
            arrivals.push(receipt);
        }
    }
    if let Some(date) = first {
        // Only move an opening that PRINT generated and the user has left intact.
        let key = "inferred_transit_open";
        if let Some(entry) = raw
            .directives
            .iter_mut()
            .find(|d| matches!(&d.value, Directive::Open(o) if o.account == transit))
        {
            let Directive::Open(open) = &mut entry.value else {
                unreachable!()
            };
            // A pooled or unchecked transit inventory cannot settle individual movements.
            let method = open.booking.get_or_insert_with(|| "STRICT".into());
            if method.eq_ignore_ascii_case("AVERAGE") || method.eq_ignore_ascii_case("NONE") {
                return Err(issue(
                    entry,
                    &raw.source_map,
                    "transit requires individual lot matching, use STRICT",
                ));
            }
            if open.meta.get(key) == Some(&MetaValue::Date(open.date)) {
                open.date = date;
                open.meta.insert(key, MetaValue::Date(date));
            } else {
                open.meta.remove(key);
            }
        } else {
            let mut open = Open::new(date, transit.clone()).with_booking("STRICT");
            open.meta.insert(key, MetaValue::Date(date));
            raw.directives
                .push(Spanned::synthesized(Directive::Open(open)));
        }
    }
    raw.directives.extend(arrivals);
    // A booked export repeats the original execution on every lot that
    // traveled to another account. Rebind all copies by permanent ID.
    for d in &mut raw.directives {
        let Directive::Transaction(tx) = &mut d.value else {
            continue;
        };
        if !tx.meta.contains_key("transfer_via") && tx.postings.iter().any(|p| p.account == transit)
        {
            return Err(issue(
                d,
                &raw.source_map,
                "transit is reserved for linked transfers",
            ));
        }
        let movement = tx.meta.contains_key("transfer_key");
        if !movement && let Err(e) = remember_inferences(tx) {
            return Err(issue(d, &raw.source_map, e));
        }
        if corrected.is_empty() {
            continue;
        }
        for p in &mut tx.postings {
            if let Some(cost) = p.value.cost.as_mut()
                && let Some(rustledger_core::LotOrigin::Fill(old, index)) =
                    cost.origin.as_deref_mut()
                && let Some((key, date)) = old
                    .event_id()
                    .and_then(|id| corrected.get(id))
                    .and_then(|fills| fills.get(index))
            {
                if let Some(key) = key {
                    *old = key.clone();
                } else {
                    cost.origin = None;
                }
                cost.date = Some(*date);
            }
        }
    }
    let unresolved_order =
        !ids.is_empty() && check_mixed_order(&raw.directives, &raw.source_map, &types, &transit)?;
    let mut book = Transfers {
        unresolved_order,
        legs,
        types,
        ..Default::default()
    };
    let mut sources = HashMap::<_, Vec<_>>::new();
    for d in &raw.directives {
        if let Directive::Pad(p) = &d.value {
            if p.account == transit || p.source_account == transit {
                return Err(issue(
                    d,
                    &raw.source_map,
                    "cannot pad the reserved transit account",
                ));
            }
            if book.active() && raw.options.padding().is_inserted() {
                sources
                    .entry(&p.account)
                    .or_default()
                    .push(&p.source_account);
            }
        }
    }
    if book.active() {
        // Only a balance assertion for the padded account can affect
        // funding, and only in the asserted commodity on either side.
        if !sources.is_empty() {
            for d in &raw.directives {
                if let Directive::Balance(b) = &d.value
                    && let Some(offsets) = sources.get(&b.account)
                {
                    for account in std::iter::once(&b.account).chain(offsets.iter().copied()) {
                        book.padded
                            .insert((account.clone(), b.amount.currency.clone()));
                    }
                }
            }
        }
        book.transit = Some(transit);
    }
    Ok(book)
}

// A manual edit to the printed acquisition date takes precedence.
fn acquisition_date(
    p: &Posting,
    date: Option<rustledger_core::NaiveDate>,
) -> Option<rustledger_core::NaiveDate> {
    if let Some(MetaValue::Date(previous)) = p.meta.get("inferred_date")
        && date == Some(*previous)
    {
        return None;
    }
    if let Some(MetaValue::Date(source)) = p.meta.get("source_cost_date")
        && let Some(rustledger_core::LotOrigin::Fill(key, _)) = p.cost.as_ref()?.origin.as_deref()
        && key
            .moment()
            .is_ok_and(|moment| Some(moment.utc_date()) == date)
    {
        return Some(*source);
    }
    date
}

// Distinguish a computed sale from a deliberate lot selection and
// an explicitly entered settlement. PRINT materializes both as numbers.
// Even an inserted fill can change the allocation. Rebook every inferred
// selection, but keep a manually edited settlement amount.
fn remember_inferences(tx: &mut Transaction) -> Result<(), String> {
    // Restore a single withdrawal before reselection. In particular STRICT
    // can sell a whole inventory even when each split alone is ambiguous.
    let mut split = false;
    // Extra currencies are clones of one blank posting. Never silently
    // discard a changed account, flag, annotation or user metadata.
    if tx
        .postings
        .iter()
        .any(|p| p.meta.contains_key("inferred_extra"))
    {
        let mut parents = tx.postings.iter().filter(|p| {
            p.meta.contains_key("inferred_units")
                && !p.meta.contains_key("inferred_extra")
                && !p.meta.contains_key("inferred_currency")
        });
        let invalid = "inferred_extra requires an unchanged copy of one inferred posting";
        let parent = parents.next().ok_or(invalid)?;
        if parents.next().is_some() {
            return Err(invalid.into());
        }
        let mut currencies = HashSet::new();
        if let Some(MetaValue::Amount(a)) = parent.meta.get("inferred_units") {
            currencies.insert(&a.currency);
        }
        let template = |p: &Posting| {
            let mut meta = p.meta.clone();
            meta.remove("inferred_extra");
            meta.remove("inferred_units");
            meta
        };
        let expected = template(parent);
        for p in tx
            .postings
            .iter()
            .filter(|p| p.meta.contains_key("inferred_extra"))
        {
            if p.account != parent.account
                || p.flag != parent.flag
                || p.price != parent.price
                || p.cost != parent.cost
                || template(p) != expected
                || !matches!(p.meta.get("inferred_units"), Some(MetaValue::Amount(a)) if currencies.insert(&a.currency))
            {
                return Err(invalid.into());
            }
        }
        tx.postings.retain_mut(|p| {
            p.value.meta.remove("inferred_extra").is_none()
                || !matches!(p.meta.get("inferred_units"), Some(MetaValue::Amount(a)) if p.amount() == Some(a))
        });
    }
    for p in &mut tx.postings {
        let marker = p.meta.get("inferred_lot");
        if let Some(marker) = marker {
            let valid = match marker {
                MetaValue::Bool(true) => true,
                MetaValue::Number(n) => n.is_integer() && !n.is_sign_negative(),
                _ => false,
            };
            if !valid
                || p.cost
                    .as_ref()
                    .is_none_or(|c| c.number.is_none() || c.currency.is_none() || c.merge)
            {
                return Err("inferred_lot requires a booked lot and a valid group".into());
            }
            if p.meta.contains_key("selector_empty") {
                return Err("selector_empty is reserved for transfers".into());
            }
            p.value.cost = Some(restore_selector(&p.value)?.unwrap_or_default());
            split = true;
        } else if let Some(key) = p.meta.keys().find(|k| {
            matches!(
                k.as_str(),
                "selector_number"
                    | "selector_total"
                    | "selector_date"
                    | "selector_currency"
                    | "selector_label"
                    | "selector_empty"
            )
        }) {
            return Err(format!("{key} requires inferred_lot on a booked posting"));
        }
        // A split withdrawal has one saved amount per lot. Keep the
        // amounts until the parts are joined, then infer the original
        // posting once. Preserve the position of its metadata on export.
        if let Some(MetaValue::Amount(previous)) = p.meta.get("inferred_units") {
            if p.amount() == Some(previous) {
                p.value.meta.insert("inferred_units", MetaValue::Bool(true));
            } else {
                p.value.meta.remove("inferred_units");
                p.value.meta.remove("inferred_currency");
            }
        } else {
            p.value.meta.remove("inferred_units");
        }
    }
    if split {
        tx.postings.dedup_by(|next, first| {
            let (Some(a), Some(b)) = (first.amount(), next.amount()) else {
                return false;
            };
            if !first.meta.contains_key("inferred_lot")
                || first.meta != next.meta
                || first.account != next.account
                || first.price != next.price
                || first.flag != next.flag
                || first.cost != next.cost
                || a.currency != b.currency
                || a.number.is_sign_negative() != b.number.is_sign_negative()
            {
                return false;
            }
            let mut merged = a.clone();
            merged.number += b.number.clone();
            first.value.units = Some(merged.into());
            true
        });
    }
    // A fill key identifies the original posting, before any split into
    // reductions. An acquisition cannot borrow a sibling's ordinal.
    // Clock corrections change the execution key but retain the event ID.
    let owner = tx.meta.get("event_id");
    for (index, p) in tx.postings.iter_mut().enumerate() {
        if let Some(rustledger_core::LotOrigin::Fill(key, ordinal)) =
            p.cost.as_ref().and_then(|c| c.origin.as_deref())
        {
            if matches!(owner, Some(MetaValue::String(id)) if key.event_id() == Some(id.as_str())) {
                if *ordinal != index as u64 {
                    return Err("lot_origin disagrees with the acquiring posting index".into());
                }
            } else if p.meta.contains_key("inferred_date")
                || p.meta.contains_key("source_cost_date")
            {
                // Date restoration below discards the original fill key.
                return Err("lot_origin disagrees with the acquiring execution. Restore its original event_id or remove the stale lot_origin".into());
            }
        }
        if let Some(cost) = p.cost.as_deref()
            && (p.meta.contains_key("inferred_date") || p.meta.contains_key("source_cost_date"))
        {
            let date = acquisition_date(p, cost.date);
            p.value.meta.remove("inferred_date");
            p.value.meta.remove("source_cost_date");
            if let Some(cost) = p.value.cost.as_mut() {
                cost.date = date;
                cost.origin = None;
            }
        }
        if matches!(p.meta.get("inferred_units"), Some(MetaValue::Bool(true))) {
            p.value.units = match p.meta.get("inferred_currency") {
                Some(MetaValue::Currency(c)) => Some(IncompleteAmount::CurrencyOnly(c.clone())),
                Some(MetaValue::Number(n)) => Some(IncompleteAmount::NumberOnly(n.clone())),
                None => None,
                _ => return Err("invalid inferred_currency".into()),
            };
        }
        if p.cost.as_ref().is_some_and(|c| c.number.is_none()) && remember_selector(&mut p.value) {
            p.value
                .meta
                .insert("inferred_lot", MetaValue::Number(Number::from(index)));
        }
        let original = match &p.units {
            Some(IncompleteAmount::Complete(_)) => continue,
            Some(IncompleteAmount::CurrencyOnly(c)) => Some(MetaValue::Currency(c.clone())),
            Some(IncompleteAmount::NumberOnly(n)) => Some(MetaValue::Number(n.clone())),
            None => None,
        };
        if let Some(value) = original {
            p.value.meta.insert("inferred_currency", value);
        }
        p.value.meta.insert("inferred_units", MetaValue::Bool(true));
    }
    Ok(())
}

// The booked price must not replace the constraints on automatic lot selection.
// Transfers allow both bare units and an explicit {} requiring a costed lot.
fn remember_transfer_selector(p: &mut Posting) -> bool {
    if p.cost.as_ref().is_some_and(|cost| cost.is_empty()) {
        p.meta.insert("selector_empty", MetaValue::Bool(true));
    }
    remember_selector(p)
}

fn remember_selector(p: &mut Posting) -> bool {
    p.cost
        .as_ref()
        .is_none_or(|spec| spec.save_selector(&mut p.meta))
}

fn restore_selector(p: &Posting) -> Result<Option<Box<CostSpec>>, String> {
    use rustledger_core::CostNumber;
    let number = |key: &str| match p.meta.get(key) {
        None => Ok(None),
        Some(MetaValue::Number(n)) => Ok(Some(n.clone())),
        _ => Err(format!("invalid {key}")),
    };
    let mut spec = CostSpec {
        number: match (number("selector_number")?, number("selector_total")?) {
            (Some(per_unit), Some(total)) => Some(CostNumber::Compound { per_unit, total }),
            (Some(value), None) => Some(CostNumber::PerUnit { value }),
            (None, Some(value)) => Some(CostNumber::Total { value }),
            (None, None) => None,
        },
        ..CostSpec::default()
    };
    for key in ["selector_currency", "selector_date", "selector_label"] {
        match (key, p.meta.get(key)) {
            (_, None) => (),
            ("selector_currency", Some(MetaValue::Currency(c))) => spec.currency = Some(c.clone()),
            ("selector_date", Some(MetaValue::Date(d))) => spec.date = Some(*d),
            ("selector_label", Some(MetaValue::String(l))) => spec.label = Some(l.clone()),
            _ => return Err(format!("invalid {key}")),
        }
    }
    match p.meta.get("selector_empty") {
        None => Ok((!spec.is_empty()).then(|| Box::new(spec))),
        Some(MetaValue::Bool(true)) if spec.is_empty() => Ok(Some(Box::new(spec))),
        _ => Err("invalid or conflicting selector_empty".into()),
    }
}

fn check_saved_lots(tx: &mut Transaction) -> Result<(), String> {
    let derived = lot_check(tx)?;
    if let Some(saved) = tx.meta.remove("lot_check") {
        if !matches!(saved, MetaValue::String(ref value) if Some(value) == derived.as_ref()) {
            return Err("saved lot_origin, basis or inferred_lot changed. Correct the source purchase or selector instead".into());
        }
    } else if let Some(check) = derived {
        // Older exports lack an independent copy of the derived values.
        // Keep this check until fresh booking can confirm them.
        tx.meta.insert("lot_check", MetaValue::String(check));
    }
    Ok(())
}

// One versioned consistency check per derived transaction. Hash only the
// booked lot, never the editable order, settlement, selector or source fill.
// Total and per-unit spellings can interchange on PRINT. Compare exact basis.
fn lot_check(tx: &Transaction) -> Result<Option<String>, String> {
    let transfer = tx.meta.contains_key("inferred_transfer_lots");
    let mut hash = None;
    for p in &tx.postings {
        let group = p.meta.get("inferred_lot");
        if group.is_none() && !transfer {
            continue;
        }
        let Some(cost) = p.cost.as_ref() else {
            continue;
        };
        let Some(amount) = p.amount() else { continue };
        let Some(basis) = cost.resolve(amount.number.clone(), tx.date) else {
            continue;
        };
        let group = match group {
            Some(MetaValue::Number(n)) => Some(n.normalize().to_string()),
            Some(MetaValue::Bool(true)) => Some("legacy".to_owned()),
            _ => None,
        };
        let row = (
            group,
            basis.number.normalize().to_string(),
            &basis.currency,
            cost.date.map(|d| d.to_string()),
            &cost.label,
            &cost.origin,
        );
        let bytes = serde_json::to_vec(&row).map_err(|e| e.to_string())?;
        hash.get_or_insert_with(blake3::Hasher::new).update(&bytes);
    }
    Ok(hash.map(|h| format!("v1-{}", h.finalize().to_hex())))
}

pub(crate) fn save_inferred_units(tx: &mut Transaction) -> Result<(), String> {
    let booked = lot_check(tx)?;
    if let Some(legacy) = tx.meta.remove("lot_check")
        && !matches!(legacy, MetaValue::String(ref value) if Some(value) == booked.as_ref())
    {
        return Err("legacy lot_origin, basis or inferred_lot differs from booking. Re-export the original journal before making corrections".into());
    }
    if let Some(check) = booked {
        tx.meta.insert("lot_check", MetaValue::String(check));
    }
    for p in &mut tx.postings {
        if matches!(p.meta.get("inferred_units"), Some(MetaValue::Bool(true)))
            && let Some(amount) = p.amount().cloned()
        {
            p.value
                .meta
                .insert("inferred_units", MetaValue::Amount(amount));
        }
    }
    Ok(())
}

// Recombine the principal of a split, automatically selected withdrawal
// before rebooking it. Keep distinct fee pairs and explicit selectors.
fn restore_principal(tx: &mut Transaction, end: usize) -> Result<(), String> {
    let mut amount = tx.postings[1].amount().ok_or("missing principal")?.clone();
    for pair in tx.postings[2..end].chunks_exact(2) {
        let units = pair[1].amount().ok_or("missing principal")?;
        if pair[0].account != tx.postings[0].account
            || units.currency != amount.currency
            || pair[0].flag != tx.postings[0].flag
            || pair[1].flag != tx.postings[1].flag
            || pair[0].meta != tx.postings[0].meta
            || pair[1].meta != tx.postings[1].meta
        {
            return Err("inconsistent split transfer. Correct the source instruction".into());
        }
        amount.number += units.number.clone();
    }
    tx.postings.drain(2..end);
    tx.postings[0].value.units = Some((-&amount).into());
    tx.postings[1].value.units = Some(amount.into());
    tx.postings[0].value.cost = restore_selector(&tx.postings[0].value)?;
    tx.postings[1].value.cost = None;
    Ok(())
}

fn restore_fees(fees: &mut Vec<Spanned<Posting>>) -> Result<(), String> {
    let mut restored: Vec<Spanned<Posting>> = Vec::new();
    for pair in fees.chunks_exact_mut(2) {
        pair[1].value.cost = None;
        let group = pair[0].meta.get("inferred_lot");
        let grouped = matches!(group, Some(MetaValue::Number(_)));
        if grouped || matches!(group, Some(MetaValue::Bool(true))) {
            pair[0].value.cost = restore_selector(&pair[0].value)?;
        }
        if grouped
            && let Some(prev) = restored.last_chunk_mut::<2>()
            && prev[0].meta.get("inferred_lot") == pair[0].meta.get("inferred_lot")
        {
            for (p, next) in prev.iter_mut().zip(pair) {
                if p.account != next.account || p.meta != next.meta || p.flag != next.flag {
                    return Err("inconsistent split fee".into());
                }
                let mut amount = p.amount().ok_or("missing fee amount")?.clone();
                let more = next.amount().ok_or("missing fee amount")?;
                if more.currency != amount.currency {
                    return Err("inconsistent split fee currency".into());
                }
                amount.number += more.number.clone();
                p.value.units = Some(amount.into());
            }
        } else {
            restored.extend_from_slice(pair);
        }
    }
    *fees = restored;
    Ok(())
}

// Legacy PRINT used the departure event ID and a matching ^xfer- link,
// or a transit route, without a transfer_key. Upgrade before *any* ordering,
// endpoint checks or inference. A link alone can be a manual cross-reference.
fn normalize_movement(tx: &mut Transaction) -> Result<(), String> {
    if tx.meta.contains_key("transfer_id") || tx.meta.contains_key("transfer_key") {
        return Ok(());
    }
    let linked = matches!(tx.meta.get("event_id"), Some(MetaValue::String(id))
        if id.starts_with("xfer-") && tx.links().iter().any(|l| l.as_str() == id));
    if linked || tx.meta.contains_key("transfer_via") {
        let key = movement_key(tx)?.to_owned();
        // A departure puts the key before its lot and route fields. A receipt
        // puts it after the route, before the lot marker and event identity.
        let receipt = tx.meta.contains_key("transfer_receipt");
        let meta = tx.meta.get_or_create_mut();
        let mut fields: Vec<_> = std::mem::take(meta).into_iter().collect();
        let at = fields
            .iter()
            .position(|(name, _)| match name.as_str() {
                "inferred_transfer_lots" => true,
                "event_id" => receipt,
                "transfer_source" | "transfer_received" => !receipt,
                _ => false,
            })
            .unwrap_or(fields.len());
        fields.insert(at, ("transfer_key".into(), MetaValue::String(key)));
        *meta = fields.into_iter().collect();
    } else if tx.meta.contains_key("inferred_transfer_lots") {
        return Err("unidentified transfer lot instructions".into());
    }
    Ok(())
}

fn movement_key(tx: &Transaction) -> Result<&str, String> {
    let mut links = tx
        .links()
        .iter()
        .filter_map(|l| l.as_str().strip_prefix("xfer-"));
    let key = links.next().ok_or("missing transfer link")?;
    if key.is_empty()
        || links.next().is_some()
        || tx
            .meta
            .get("transfer_key")
            .is_some_and(|value| !matches!(value,MetaValue::String(id) if id==key))
    {
        return Err("transfer ID and link disagree".into());
    }
    Ok(key)
}

struct PaddedWithdrawal {
    index: usize,
    account: Account,
    currency: rustledger_core::Currency,
    balance: Number,
    uncertain: Number,
}

/// Movement instructions, never an independent inventory. All lot decisions
/// use the engine that is about to book this transaction.
#[derive(Default)]
pub(crate) struct Transfers {
    unresolved_order: bool,
    legs: HashMap<String, Leg>,
    holdings: HashMap<String, Vec<Lot>>,
    transit: Option<Account>,
    padded: HashSet<(Account, rustledger_core::Currency)>,
    pub(crate) frozen_pads: Option<Vec<Directive>>,
    types: rustledger_core::AccountTypes,
    funding: Vec<PaddedWithdrawal>,
    credit_day: Option<rustledger_core::NaiveDate>,
    calendar_credits: HashMap<(Account, rustledger_core::Currency), Number>,
}

impl Transfers {
    pub(crate) fn check_booked_order(
        &self,
        entries: &[Entry],
        sources: &SourceMap,
    ) -> Result<(), ProcessError> {
        if self.unresolved_order {
            let transit = Account::new(format!("{}:Transit", self.types.assets));
            check_mixed_order(entries, sources, &self.types, &transit)?;
        }
        Ok(())
    }

    pub(crate) fn active(&self) -> bool {
        !self.legs.is_empty()
    }

    pub(crate) fn check_accounts(
        &self,
        entries: &[Entry],
        sources: &SourceMap,
        accounts: &rustledger_core::AccountTable,
    ) -> Result<(), ProcessError> {
        if !self.active() {
            return Ok(());
        }
        for d in entries {
            let Directive::Transaction(tx) = &d.value else {
                continue;
            };
            if !tx.meta.contains_key("transfer_key") {
                continue;
            }
            // Check pending and returned instructions at departure. A completed
            // delayed transfer must also be admissible on the actual receipt day.
            let destination_field =
                if matches!(tx.meta.get("transfer_return"), Some(MetaValue::Bool(true))) {
                    "transfer_source"
                } else {
                    "transfer_destination"
                };
            let dest = match tx.meta.get(destination_field) {
                Some(MetaValue::Account(account)) => account,
                None if tx.postings.len() >= 2 => &tx.postings[1].account,
                _ => return Err(issue(d, sources, "missing transfer destination")),
            };
            let check =
                |account: &Account, amount: Option<&rustledger_core::Amount>, role: &str| {
                    let Some(open) = accounts.get(account) else {
                        return Err(issue(
                            d,
                            sources,
                            format!("transfer {role} {account} was never opened"),
                        ));
                    };
                    if !open.active(tx.date) {
                        return Err(issue(
                            d,
                            sources,
                            format!("inactive transfer {role} {account} on {}", tx.date),
                        ));
                    }
                    if let Some(amount) = amount
                        && !open.currencies.is_empty()
                        && !open.currencies.contains(&amount.currency)
                    {
                        return Err(issue(
                            d,
                            sources,
                            format!(
                                "transfer {role} {account} does not accept {}",
                                amount.currency
                            ),
                        ));
                    }
                    Ok(())
                };
            check(
                dest,
                tx.postings.first().and_then(|p| p.amount()),
                "destination",
            )?;
            for posting in &tx.postings {
                check(&posting.account, posting.amount(), "account")?;
            }
        }
        Ok(())
    }

    pub(crate) fn resolve(
        &mut self,
        engine: &BookingEngine,
        tx: &mut Transaction,
    ) -> Result<bool, String> {
        let Some(id) = string(tx, "event_id") else {
            return Ok(false);
        };
        let Some(mut leg) = self.legs.remove(&id) else {
            return Ok(false);
        };
        let replay = matches!(leg, Leg::Replay);
        let mut principal_end = 2;
        if replay {
            if tx.postings.is_empty() || !tx.postings.len().is_multiple_of(2) {
                return Err("incomplete exported transfer".into());
            }
            let receipt = tx.meta.contains_key("transfer_receipt");
            let destination = match tx.meta.get("transfer_destination") {
                Some(MetaValue::Account(a)) => a,
                _ => &tx.postings[1].account,
            };
            let principal = tx.postings[0].amount().ok_or("missing transfer amount")?;
            principal_end = 0;
            for (index, pair) in tx.postings.chunks_exact(2).enumerate() {
                let units = pair[0].amount().ok_or("missing transfer amount")?;
                if units.number >= Number::ZERO
                    || pair[1].amount() != Some(&(-units))
                    || pair[0].cost != pair[1].cost
                    || pair[0].account == pair[1].account
                    || pair
                        .iter()
                        .any(|p| p.price.is_some() || p.cost.as_ref().is_some_and(|c| c.merge))
                {
                    return Err("invalid exported transfer pair".into());
                }
                if pair[1].account == tx.postings[1].account {
                    if principal_end != 2 * index
                        || pair[0].account != tx.postings[0].account
                        || units.currency != principal.currency
                    {
                        return Err("inconsistent transfer principal".into());
                    }
                    principal_end += 2;
                } else {
                    if receipt {
                        return Err("receipt may only contain the transferred principal".into());
                    }
                    rustledger_core::Transfer::validate_fee_accounts(
                        pair,
                        destination,
                        &self.types,
                    )?;
                }
            }
            if matches!(
                tx.meta.get("inferred_transfer_lots"),
                Some(MetaValue::Bool(true))
            ) {
                restore_principal(tx, principal_end)?;
                principal_end = 2;
                leg = string(tx, "transfer_receipt").map_or(Leg::Send, Leg::Receive);
            }
        }
        // A manually selected principal can still have an automatic fee.
        let mut fees = tx.postings.split_off(principal_end);
        if replay {
            restore_fees(&mut fees)?;
        }
        let costs = match leg {
            Leg::Send => {
                let lots = source_lots(engine, tx)?;
                if tx.meta.contains_key("transfer_via") && !tx.meta.contains_key("transfer_pending")
                {
                    self.holdings.insert(id, lots.clone());
                }
                lots
            }
            Leg::Receive(parent) => {
                let lots = self
                    .holdings
                    .remove(&parent)
                    .ok_or("receipt must follow departure")?;
                if lots.is_empty() {
                    // Other transfers can hold costed lots in transit at the same time.
                    tx.postings[0]
                        .value
                        .meta
                        .insert("allow_uncosted", MetaValue::Bool(true));
                } else {
                    // A correction can give an earlier uncosted movement a basis.
                    tx.postings[0].value.meta.remove("allow_uncosted");
                    let received = tx.postings[1].amount().ok_or("missing receipt amount")?;
                    if lots.iter().any(|(a, _)| a.currency != received.currency)
                        || lots
                            .iter()
                            .fold(Number::ZERO, |total, (a, _)| total + a.number.clone())
                            != received.number
                    {
                        return Err("receipt differs from departure".into());
                    }
                }
                lots
            }
            Leg::Replay => Vec::new(),
        };
        if !costs.is_empty() {
            let pair = std::mem::take(&mut tx.postings);
            for (units, cost) in costs {
                for (i, p) in pair.iter().enumerate() {
                    let mut p = p.clone();
                    p.value.units = Some(if i == 0 { -&units } else { units.clone() }.into());
                    p.value.cost = Some(cost.clone());
                    tx.postings.push(p);
                }
            }
        }
        if !fees.is_empty() {
            // A transaction-local preview lets fees use what remains after
            // the principal. Commit the whole transaction only once.
            let mut preview = engine.clone();
            preview
                .book_interpolate_apply_recorded(&mut tx.clone())
                .map_err(|e| e.to_string())?;
            resolve_fees(&mut preview, tx, &mut fees)?;
            self.record_funding(None, tx, &preview, &fees)?;
            tx.postings.extend(fees);
        }
        Ok(true)
    }

    // A calendar deposit may have arrived after a timed withdrawal.
    // Track only its contribution, never a second inventory.
    pub(crate) fn record_calendar_funding(&mut self, tx: &Transaction) {
        if tx.meta.contains_key("executed_at") {
            return;
        }
        if self.credit_day != Some(tx.date) {
            self.calendar_credits.clear();
            self.credit_day = Some(tx.date);
        }
        for p in &tx.postings {
            if p.cost.is_none()
                && let Some(a) = p.amount()
            {
                *self
                    .calendar_credits
                    .entry((p.account.clone(), a.currency.clone()))
                    .or_default() += a.number.clone();
            }
        }
    }

    fn check_funding(
        account: &Account,
        currency: &rustledger_core::Currency,
        available: Number,
        uncertain: Number,
        padded: bool,
    ) -> Result<(), String> {
        if available < Number::ZERO {
            let suffix = if padded { " after padding" } else { "" };
            return Err(format!(
                "insufficient {currency} inventory in {account} for transfer{suffix}"
            ));
        }
        if available < uncertain {
            return Err(format!(
                "ambiguous execution order for {account} {currency}. The transfer needs a date-only deposit. Supply the missing time or use dates consistently for that day"
            ));
        }
        Ok(())
    }

    pub(crate) fn record_funding(
        &mut self,
        committed_index: Option<usize>,
        tx: &Transaction,
        engine: &BookingEngine,
        postings: &[Spanned<Posting>],
    ) -> Result<(), String> {
        for p in postings.iter().step_by(2) {
            let currency = &p.amount().ok_or("missing transfer units")?.currency;
            if p.cost.is_some()
                && engine.account_method(&p.account) == rustledger_core::BookingMethod::None
            {
                return Err(format!(
                    "costed transfer from {} requires lot matching. Booking NONE cannot verify the basis",
                    p.account
                ));
            }
            let balance = engine.inventory(&p.account).map_or(Number::ZERO, |inv| {
                let total = inv.units(currency);
                if p.cost.is_some() {
                    return total;
                }
                // A costed position must never fund an uncosted transfer or fee.
                let free = inv
                    .positions()
                    .filter(|pos| pos.cost.is_none() && pos.units.currency == *currency)
                    .fold(Number::ZERO, |sum, pos| sum + pos.units.number.clone());
                total.min(free)
            });
            let uncertain = if p.cost.is_none()
                && tx.meta.contains_key("executed_at")
                && self.credit_day == Some(tx.date)
            {
                self.calendar_credits
                    .get(&(p.account.clone(), currency.clone()))
                    .cloned()
                    .unwrap_or_default()
                    .max(Number::ZERO)
            } else {
                Number::ZERO
            };
            if !self.padded.is_empty()
                && self.padded.contains(&(p.account.clone(), currency.clone()))
            {
                if let Some(i) = committed_index {
                    self.funding.push(PaddedWithdrawal {
                        index: i,
                        account: p.account.clone(),
                        currency: currency.clone(),
                        balance,
                        uncertain,
                    });
                }
            } else {
                Self::check_funding(&p.account, currency, balance, uncertain, false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(
        &mut self,
        entries: &[Entry],
        sources: &SourceMap,
    ) -> Result<(), ProcessError> {
        let Some(transit) = &self.transit else {
            return Ok(());
        };
        validate_transit(entries, sources, transit)?;
        if self.funding.is_empty() {
            return Ok(());
        }
        // Pads can depend on later assertions and interpolated amounts. Use
        // the same booked pad plan as reports against the exact balances
        // captured at each withdrawal, without replaying transactions.
        let result = rustledger_booking::process_pads_by_ref(
            entries.iter().map(|d| &d.value),
            rustledger_booking::Padding::DEFAULT,
        );
        let mut plan: Vec<_> = result
            .padding_origins
            .iter()
            .zip(&result.padding_transactions)
            .collect();
        plan.sort_by_key(|(origin, _)| origin.pad);
        let mut pads = plan.into_iter().peekable();
        let mut adjustments = HashMap::<_, Number>::new();
        for PaddedWithdrawal {
            index: i,
            account,
            currency: ccy,
            balance,
            uncertain,
        } in self.funding.drain(..)
        {
            while let Some((_, tx)) = pads.next_if(|(origin, _)| origin.pad < i) {
                for p in &tx.postings {
                    let amount = p.amount().expect("padding has explicit units");
                    *adjustments
                        .entry((p.account.clone(), amount.currency.clone()))
                        .or_default() += amount.number.clone();
                }
            }
            let available = balance
                + adjustments
                    .get(&(account.clone(), ccy.clone()))
                    .cloned()
                    .unwrap_or_default();
            Self::check_funding(&account, &ccy, available, uncertain, true)
                .map_err(|message| issue(&entries[i], sources, message))?;
        }
        self.frozen_pads = Some(
            result
                .padding_transactions
                .into_iter()
                .map(Directive::Transaction)
                .collect(),
        );
        Ok(())
    }
}

// Only costed activity and transfers need this check. Ordinary cash entries
// can share a day with timed activity without a fabricated execution time.
// Return whether booking must repeat this check with resolved commodities.
fn check_mixed_order(
    entries: &[Entry],
    sources: &SourceMap,
    types: &rustledger_core::AccountTypes,
    transit: &Account,
) -> Result<bool, ProcessError> {
    let mut seen = HashMap::new();
    let mut unresolved = false;
    let expenses = &types.expenses;
    for d in entries {
        let Directive::Transaction(tx) = &d.value else {
            continue;
        };
        let timed = tx.meta.contains_key("executed_at");
        let transfer = tx.meta.contains_key("transfer_key");
        for p in &tx.postings {
            if p.account.as_str().split(':').next() == Some(expenses.as_str())
                || (p.account == *transit && tx.meta.contains_key("transfer_via"))
                || (p.cost.is_none() && !transfer)
            {
                continue;
            }
            let Some(asset) = p.units.as_ref().and_then(|u| u.currency()) else {
                unresolved = true;
                continue;
            };
            let key = (tx.date, &p.account, asset);
            if seen.insert(key, timed).is_some_and(|prev| prev != timed) {
                return Err(issue(
                    d,
                    sources,
                    format!(
                        "ambiguous execution order for {} {asset}. Supply the missing time or use dates consistently for that day",
                        p.account
                    ),
                ));
            }
        }
    }
    Ok(unresolved)
}

type Lot = (rustledger_core::Amount, Box<rustledger_core::CostSpec>);

fn source_lots(engine: &BookingEngine, tx: &Transaction) -> Result<Vec<Lot>, String> {
    let source = &tx.postings[0];
    let units = source
        .units
        .as_ref()
        .and_then(|u| u.as_amount())
        .ok_or("transfer needs explicit units")?;
    if matches!(
        source.meta.get("allow_uncosted"),
        Some(MetaValue::Bool(true))
    ) {
        if source.cost.is_some() {
            return Err("allow_uncosted cannot be combined with a cost selector".into());
        }
        return Ok(Vec::new());
    }
    let inv = engine.inventory(&source.account);
    let tracked = inv.is_some_and(|v| {
        v.positions()
            .any(|p| p.units.currency == units.currency && p.cost.is_some())
    });
    if !tracked && source.cost.is_none() {
        return Ok(vec![]);
    }
    if !tracked {
        return Err("insufficient costed inventory for transfer".into());
    }
    let mut request = tx.clone();
    request.postings.truncate(1);
    request.postings[0]
        .value
        .cost
        .get_or_insert_with(Default::default);
    let booked = engine.book(&request).map_err(|e| e.to_string())?;
    let mut lots = Vec::new();
    let mut total = Number::ZERO;
    for p in booked.transaction.postings {
        if p.booking != rustledger_core::BookingDecision::Reduce {
            return Err(format!(
                "costed transfer requires a matched source lot in {}. Check the booking method and available lots",
                source.account
            ));
        }
        let lot = p
            .value
            .units
            .and_then(|v| v.into_amount())
            .ok_or("missing transfer lot units")?;
        let mut cost = p.value.cost.ok_or("transfer lost acquisition basis")?;
        if cost.date.is_none() && cost.origin.is_none() {
            // An undated pool must stay undated when booked into FIFO.
            cost.origin = Some(Box::new(rustledger_core::LotOrigin::Pooled));
        }
        if cost.number.is_none() || cost.currency.is_none() || cost.merge {
            return Err("unresolved transfer lot basis".into());
        }
        total += lot.number.clone();
        lots.push((-lot, cost));
    }
    if total != units.number {
        return Err("transfer lost units".into());
    }
    Ok(lots)
}

fn expand(
    tx: &mut Transaction,
    transit: &Account,
    types: &rustledger_core::AccountTypes,
    transfers: &mut HashSet<String>,
    legs: &mut HashMap<String, Leg>,
    first: &mut Option<rustledger_core::NaiveDate>,
) -> Result<Option<Transaction>, String> {
    use rustledger_core::{Settlement, Transfer};
    let Transfer {
        id,
        source,
        destination: dest,
        principal,
        settlement,
        ..
    } = Transfer::read(tx, types)?.ok_or("missing transfer ID")?;
    if !transfers.insert(id.clone()) {
        return Err(format!("duplicate transfer_id {id}"));
    }
    let event = string(tx, "event_id").ok_or("missing identity")?;
    tx.meta.remove("transfer_id");
    tx.meta
        .insert("transfer_key", MetaValue::String(id.clone()));
    let automatic = remember_transfer_selector(&mut tx.postings[0].value);
    if automatic {
        tx.meta
            .insert("inferred_transfer_lots", MetaValue::Bool(true));
    }
    tx.links_mut().insert(format!("xfer-{id}").into());
    movement_key(tx)?;
    legs.insert(event.clone(), Leg::Send);
    let raw = tx
        .meta
        .remove("received")
        .or_else(|| tx.meta.remove("returned_at"));
    if settlement == Settlement::Immediate {
        if let Some(value) = raw {
            tx.meta.insert("transfer_received", value);
        }
        return Ok(None);
    }
    *first = Some(first.map_or(tx.date, |d| d.min(tx.date)));
    tx.meta
        .insert("transfer_source", MetaValue::Account(source.clone()));
    tx.meta
        .insert("transfer_destination", MetaValue::Account(dest.clone()));
    tx.meta
        .insert("transfer_via", MetaValue::Account(transit.clone()));
    if settlement == Settlement::Pending {
        tx.meta.insert("transfer_pending", MetaValue::Bool(true));
    }
    let mut recipient = tx.postings[1].clone();
    if matches!(settlement, Settlement::Pending | Settlement::Returned(_)) {
        // Keep destination evidence on the outgoing movement. A return to
        // the sender is not proof of receipt by the intended destination.
        tx.postings[1].value.account = transit.clone();
        recipient = Spanned::synthesized(rustledger_core::Posting::new(
            source.clone(),
            principal.clone(),
        ));
    } else {
        tx.postings[1].value = rustledger_core::Posting::new(transit.clone(), principal.clone());
    }
    let (end, back) = match settlement {
        Settlement::Received(end) => (end, false),
        Settlement::Returned(end) => (end, true),
        Settlement::Pending | Settlement::Immediate => return Ok(None),
    };
    let mut receipt = Transaction::new(end.utc_date(), tx.narration.clone());
    receipt
        .meta
        .insert("transfer_receipt", MetaValue::String(event.clone()));
    receipt
        .meta
        .insert("transfer_source", MetaValue::Account(source.clone()));
    receipt
        .meta
        .insert("transfer_destination", MetaValue::Account(dest));
    receipt
        .meta
        .insert("transfer_via", MetaValue::Account(transit.clone()));
    receipt.meta.insert("transfer_key", MetaValue::String(id));
    if automatic {
        receipt
            .meta
            .insert("inferred_transfer_lots", MetaValue::Bool(true));
    }
    receipt.flag = tx.flag;
    receipt.payee = tx.payee.clone();
    receipt.set_tags(tx.tags().clone());
    receipt.set_links(tx.links().clone());
    let child = format!("{event}/receipt");
    receipt
        .meta
        .insert("event_id", MetaValue::String(child.clone()));
    legs.insert(child, Leg::Receive(event));
    if let Some(MetaValue::String(raw)) = raw
        && matches!(end, Moment::Instant(_))
    {
        receipt.meta.insert("executed_at", MetaValue::String(raw));
    }
    if back {
        recipient.value.account = source;
        receipt
            .meta
            .insert("transfer_return", MetaValue::Bool(true));
    }
    receipt.postings.push(
        Spanned::new(
            rustledger_core::Posting::new(transit.clone(), -principal),
            recipient.span,
        )
        .with_file_id(usize::from(recipient.file_id)),
    );
    receipt.postings.push(recipient);
    Ok(Some(receipt))
}

fn resolve_fees(
    engine: &mut BookingEngine,
    tx: &Transaction,
    fees: &mut Vec<Spanned<rustledger_core::Posting>>,
) -> Result<(), String> {
    let mut resolved = Vec::new();
    if fees.len() % 2 != 0 {
        return Err("record each transfer fee as a withdrawal and an expense".into());
    }
    for (group, pair) in fees.chunks_exact_mut(2).enumerate() {
        let sent = pair[0].amount().ok_or("missing fee amount")?;
        if sent.number >= Number::ZERO
            || pair[1].amount() != Some(&(-sent))
            || pair[1].cost.is_some()
            || pair.iter().any(|p| p.price.is_some())
        {
            return Err(
                "record each fee as a withdrawal and equal expense in the same asset".into(),
            );
        }
        let automatic = remember_transfer_selector(&mut pair[0].value);
        let mut fee = tx.clone();
        fee.postings = pair.to_vec();
        let lots = source_lots(engine, &fee)?;
        if !lots.is_empty() {
            fee.postings.clear();
            for (units, cost) in lots {
                for (i, p) in pair.iter().enumerate() {
                    let mut p = p.clone();
                    if i == 0 && automatic {
                        p.value
                            .meta
                            .insert("inferred_lot", MetaValue::Number(Number::from(group)));
                    }
                    p.value.units = Some(if i == 0 { -&units } else { units.clone() }.into());
                    p.value.cost = Some(cost.clone());
                    fee.postings.push(p);
                }
            }
        }
        engine
            .book_interpolate_apply_recorded(&mut fee)
            .map_err(|e| e.to_string())?;
        resolved.extend(fee.postings);
    }
    *fees = resolved;
    Ok(())
}

// Reconcile the virtual account by movement and lot, even when reloading
// booked PRINT output. No unrelated entry can consume another transfer.
fn validate_transit(
    entries: &[Entry],
    sources: &SourceMap,
    transit: &Account,
) -> Result<(), ProcessError> {
    let mut sends = BTreeMap::new();
    let mut arrivals = BTreeMap::new();
    for d in entries {
        let Directive::Transaction(tx) = &d.value else {
            continue;
        };
        let via = tx.meta.get("transfer_via");
        let receipt = string(tx, "transfer_receipt");
        let touched = tx.postings.iter().any(|p| p.account == *transit);
        if !touched && via.is_none() && receipt.is_none() {
            continue;
        }
        let err = |msg: &str| issue(d, sources, msg);
        let (
            Some(MetaValue::Account(src)),
            Some(MetaValue::Account(dst)),
            Some(MetaValue::Account(v)),
        ) = (
            tx.meta.get("transfer_source"),
            tx.meta.get("transfer_destination"),
            via,
        )
        else {
            return Err(err("transit is reserved for linked transfers"));
        };
        if v != transit || !touched || src == dst || src == transit || dst == transit {
            return Err(err("invalid transit route"));
        }
        let event = string(tx, "event_id").ok_or_else(|| err("missing transfer event ID"))?;
        let pending = matches!(tx.meta.get("transfer_pending"), Some(MetaValue::Bool(true)));
        let returned = matches!(tx.meta.get("transfer_return"), Some(MetaValue::Bool(true)));
        if tx.meta.contains_key("transfer_receipt") != receipt.is_some()
            || tx.meta.contains_key("transfer_pending") != pending
            || tx.meta.contains_key("transfer_return") != returned
            || (pending && receipt.is_some())
            || (returned && receipt.is_none())
        {
            return Err(err("invalid transit settlement marker"));
        }
        let mut lots = Vec::new();
        for (i, p) in tx.postings.iter().enumerate() {
            if p.account != *transit {
                continue;
            }
            let sent = receipt.is_none();
            let expected = if sent || returned { src } else { dst };
            let other = if sent {
                i.checked_sub(1)
            } else {
                i.checked_add(1)
            }
            .and_then(|j| tx.postings.get(j))
            .ok_or_else(|| err("transit posting has no counterpart"))?;
            let units = p
                .amount()
                .ok_or_else(|| err("transit requires explicit amounts"))?;
            if units.number.is_zero()
                || units.number.is_sign_negative() == sent
                || other.account != *expected
                || other.amount() != Some(&(-units))
                || p.cost != other.cost
                || p.price.is_some()
                || other.price.is_some()
            {
                return Err(err(
                    "transfer principal, account or acquisition basis changed",
                ));
            }
            lots.push((if sent { units.clone() } else { -units }, p.cost.clone()));
        }
        let route = (src, dst, movement_key(tx).map_err(|e| err(&e))?, lots);
        let moment = d.value.moment().map_err(|e| err(&e))?;
        if let Some(parent) = receipt {
            if event != format!("{parent}/receipt")
                || arrivals.insert(parent, (route, moment, d)).is_some()
            {
                return Err(err("invalid or duplicate transit receipt"));
            }
        } else {
            sends.insert(event, (route, moment, d, pending));
        }
    }
    for (event, (sent, start, d, pending)) in sends {
        match (pending, arrivals.remove(&event)) {
            (true, None) => {}
            (false, Some((received, end, _)))
                if sent == received
                    && match (start, end) {
                        (Moment::Instant(a), Moment::Instant(b)) => a < b,
                        (Moment::Date(a), Moment::Date(b)) => a < b,
                        _ => false,
                    } => {}
            _ => {
                return Err(issue(
                    d,
                    sources,
                    "transfer must be pending or have one matching later receipt or return",
                ));
            }
        }
    }
    if let Some((_, _, d)) = arrivals.into_values().next() {
        return Err(issue(d, sources, "transit receipt has no departure"));
    }
    Ok(())
}

/// Return a journal with missing timed IDs inserted. Only the supplied file
/// is edited. Includes are separate sources. Refuse ambiguous header layouts
/// instead of modifying a multiline string.
pub fn assign_event_ids(source: &str) -> Result<String, String> {
    let parsed = rustledger_parser::parse(source);
    if !parsed.errors.is_empty() {
        return Err("repair parse errors before assigning event IDs".into());
    }
    let mut ids = HashSet::new();
    reserve_ids(&parsed.directives, &mut ids)?;
    let (result, verified) = insert_ids(source, &parsed, &mut ids)?;
    validate_copy(verified)?;
    Ok(result)
}

fn reserve_ids(entries: &[Entry], ids: &mut HashSet<String>) -> Result<(), String> {
    for d in entries {
        crate::validate_directive(&d.value)?;
        if let Some(MetaValue::String(id)) = d.value.meta().get("event_id")
            && !ids.insert(id.clone())
        {
            return Err(format!("duplicate event_id {id}"));
        }
    }
    Ok(())
}

fn insert_ids(
    source: &str,
    parsed: &rustledger_parser::ParseResult,
    ids: &mut HashSet<String>,
) -> Result<(String, rustledger_parser::ParseResult), String> {
    let mut result = String::with_capacity(source.len());
    let mut cursor = 0;
    for d in &parsed.directives {
        if !rustledger_core::has_execution(d.value.meta())
            || d.value.meta().contains_key("event_id")
        {
            continue;
        }
        let base = event_id(&d.value)?;
        let mut id = base.clone();
        let mut n = 1;
        while !ids.insert(id.clone()) {
            n += 1;
            id = format!("{base}-{n}");
        }
        let start = d.span.start();
        let end = source[start..]
            .find('\n')
            .map_or(source.len(), |i| start + i + 1);
        let newline = if source[start..end].ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        result.push_str(&source[cursor..end]);
        if !result.ends_with('\n') {
            result.push_str(newline);
        }
        result.push_str(&format!(
            "  event_id: \"{}\"{newline}",
            rustledger_core::format::escape_string(&id)
        ));
        cursor = end;
    }
    result.push_str(&source[cursor..]);
    let verified = rustledger_parser::parse(&result);
    if !verified.errors.is_empty() || verified.directives.len()!=parsed.directives.len()
        || verified.directives.iter().any(|d|rustledger_core::has_execution(d.value.meta()) && !matches!(d.value.meta().get("event_id"),Some(MetaValue::String(s)) if !s.trim().is_empty())) {
        return Err("could not safely insert IDs. Add event_id manually to multiline headers".into());
    }
    Ok((result, verified))
}

fn validate_copy(verified: rustledger_parser::ParseResult) -> Result<(), String> {
    // Check the proposed journal with the same expansion as booking. This
    // also reserves IDs of receipts and returns which have no source line.
    let mut options = crate::Options::default();
    for (name, value, _) in verified.options {
        options.set(&name, &value);
    }
    let mut raw = LoadResult {
        directives: verified.directives,
        options,
        plugins: vec![],
        source_map: SourceMap::new(),
        errors: vec![],
        display_context: Default::default(),
    };
    prepare(&mut raw).map_err(|error| error.to_string())?;
    Ok(())
}

/// Assign IDs in one namespace across the entire local text journal.
/// Return relative paths and complete new contents. Never edit the original.
///
/// # Errors
/// Reject incomplete, encrypted, non-portable or conflicting input before writing.
pub fn assign_journal_ids(
    path: &std::path::Path,
) -> Result<Vec<(std::path::PathBuf, String)>, String> {
    use crate::{DiskFileSystem, FileSystem, Loader, VirtualFileSystem};
    let read = |loader: &mut Loader, path: &std::path::Path| -> Result<LoadResult, String> {
        let raw = loader.load(path).map_err(|e| e.to_string())?;
        if let Some(e) = raw.errors.iter().find(|e| e.blocks_queries()) {
            return Err(e.to_string());
        }
        Ok(raw)
    };
    let raw = read(&mut Loader::new().with_path_security(true), path)?;
    let files = raw.source_map.files();
    let main = files.first().ok_or("no entry file")?;
    let root = main.dir();
    let mut ids = HashSet::new();
    reserve_ids(&raw.directives, &mut ids)?;
    let mut copies = Vec::with_capacity(files.len());
    let mut fs = VirtualFileSystem::new();
    for file in files {
        if DiskFileSystem.is_encrypted(&file.opened_path) || file.path != file.opened_path {
            return Err(format!(
                "expected a plain journal without symlinks: {}",
                file.opened_path.display()
            ));
        }
        let relative = file
            .opened_path
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_owned();
        let parsed = rustledger_parser::parse(&file.source);
        if parsed
            .includes
            .iter()
            .any(|(name, _)| std::path::Path::new(name).is_absolute())
        {
            return Err("use relative includes for a portable journal copy".into());
        }
        let (text, _) = insert_ids(&file.source, &parsed, &mut ids)?;
        fs.add_file(&relative, text.clone());
        copies.push((relative, text));
    }
    // Resolve the copied include graph again, before publishing any file.
    // Preparation reserves generated receipt IDs and checks ties across files.
    let mut verified = read(
        &mut Loader::new().with_filesystem(Box::new(fs)),
        &copies[0].0,
    )?;
    if verified.source_map.files().len() != files.len()
        || verified.directives.len() != raw.directives.len()
    {
        return Err("the journal copy changed the include graph".into());
    }
    prepare(&mut verified).map_err(|e| e.to_string())?;
    Ok(copies)
}

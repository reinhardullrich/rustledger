//! Transaction validation.

use rustc_hash::FxHashMap;
use rustledger_core::Number;
use rustledger_core::{Amount, BookingMethod, Inventory, NaiveDate, Posting, Transaction};

use super::helpers::push_account_not_open;
use crate::error::{ErrorCode, ValidationError};
use crate::{AccountState, LedgerState, PendingPostingError};

/// Early-phase transaction validation — runs on pre-booking directives.
///
/// Reports the structural checks that need the pre-booking shape (posting
/// count, multiple elided amounts, negative costs). Account errors on the
/// postings — presence (E1001) and the open/close dates — are judged
/// against the provisional pre-plugin table and HELD under the
/// transaction's source identity (`location`), not reported: the late
/// phase judges every posting it sees against the post-plugin accounts and
/// drops the held errors, so only a posting late never sees (booking
/// dropped it, or booking refused its transaction) is reported from here.
/// See `LedgerState::pending_posting_errors`.
///
/// Currency-constraint checking (which calls `posting.amount()`) is
/// deliberately deferred to the late phase, since elided postings have
/// `units: None` here.
///
/// It reads `state` and writes nothing to it: the judgments it holds come
/// back, with the transaction's source identity they are held under, for
/// the caller to add to `LedgerState::pending_posting_errors` in the
/// stream's order. So the early walk can run it on many transactions at
/// once (`FastPath::ParallelValidation`).
pub fn validate_transaction_early(
    state: &LedgerState,
    txn: &Transaction,
    location: Option<(rustledger_parser::Span, u16)>,
    errors: &mut Vec<ValidationError>,
) -> Option<((u16, rustledger_parser::Span), Vec<PendingPostingError>)> {
    if !validate_transaction_structure(txn, errors) {
        return None;
    }
    // Only a transaction with a real source identity can be matched up in
    // late. A synthesized one shares the `(SYNTHESIZED_FILE_ID, Span::ZERO)`
    // sentinel, one at a placeholder location (#2713) shares its
    // placeholder's id, and an unspanned caller has no identity; all hand
    // late the same list (no booking or plugins in between), so late covers
    // them.
    let (span, file_id) = location?;
    if !rustledger_core::is_source_file_id(file_id) {
        return None;
    }
    let mut held = Vec::new();
    for (i, posting) in txn.postings.iter().enumerate() {
        let mut found = Vec::new();
        match state.early_accounts.get(&posting.account) {
            Some(&(opened, closed)) => {
                lifecycle_errors(txn, posting, opened, closed, &mut found);
            }
            None => push_account_not_open(state, &posting.account, txn.date, "Account", &mut found),
        }
        // One judgment per account per transaction, as late makes.
        if !found.is_empty() && !first_posting_to_account(txn, i) {
            continue;
        }
        for mut error in found {
            error.span = Some(span);
            error.file_id = Some(file_id);
            held.push(PendingPostingError {
                posting: (posting.file_id, posting.span),
                account: posting.account.clone(),
                // Booking can drop any posting whose amount it has to
                // interpolate: fully elided, or a currency with no number.
                elided: posting.amount().is_none(),
                error,
            });
        }
    }
    (!held.is_empty()).then_some(((file_id, span), held))
}

/// Late-phase transaction validation — runs on post-booking, post-plugin
/// directives.
///
/// The authority on every posting it sees: account presence (E1001), the
/// open/close dates, and the currency constraint, against the accounts the
/// post-plugin stream opened. Then the balance residual and the inventory
/// updates (lot matching, capital gains).
///
/// `index` is the transaction's index in the late stream, by which booking's
/// record ([`rustledger_booking::BookingRecord`]) names it.
pub fn validate_transaction_late(
    state: &mut LedgerState,
    txn: &Transaction,
    index: usize,
    location: Option<(rustledger_parser::Span, u16)>,
    errors: &mut Vec<ValidationError>,
) {
    // This transaction's account errors (presence, open/close dates), each
    // with its account: listed in account order once the postings are read,
    // as beancount lists them (it checks the sorted set of accounts an entry
    // references: `Liabilities:X` then `Assets:Y` written is `Assets:Y`
    // first; #3231). Empty, and so free, on a clean transaction.
    let mut account_errors: Vec<(&str, ValidationError)> = Vec::new();
    for (i, posting) in txn.postings.iter().enumerate() {
        // Presence and the open/close dates are judged once per account per
        // transaction, as beancount does (it checks the set of accounts an
        // entry references). Booking can split one posting into several to
        // the same account (a reduction across lots, an elided posting
        // absorbing two currencies), which must not multiply the error.
        //
        // The duplicate check runs only once an error was found, so the
        // clean path pays nothing for it.
        let before = errors.len();
        let account_state = state.accounts.get(&posting.account);
        match account_state {
            Some(account_state) => validate_account_lifecycle(txn, posting, account_state, errors),
            None => push_account_not_open(state, &posting.account, txn.date, "Account", errors),
        }
        if errors.len() > before {
            if first_posting_to_account(txn, i) {
                account_errors.extend(
                    errors
                        .drain(before..)
                        .map(|e| (posting.account.as_str(), e)),
                );
            } else {
                errors.truncate(before);
            }
        }
        if let Some(account_state) = account_state {
            validate_posting_currency(state, txn, posting, account_state, errors);
        }
    }
    if !account_errors.is_empty() {
        // Stable: one account's errors keep their order.
        account_errors.sort_by(|a, b| a.0.cmp(b.0));
        errors.extend(account_errors.into_iter().map(|(_, e)| e));
    }

    // The early phase's held judgments of this transaction's postings: late
    // just judged every posting still here, so drop them — except an elided
    // posting booking removed (a zero-value interpolation), which only early
    // saw. That is the elided-zero-to-unopened-account case beancount misses
    // (#877), which rustledger reports on purpose.
    //
    // A posting is "removed" when no posting here carries its source
    // identity or its account. The account half matters when the identity
    // is gone for another reason: the Python plugin bridge does not carry
    // posting spans, so after a Python plugin no posting has its identity,
    // and a posting still naming the account was just judged above. (A
    // Python plugin that RENAMES an elided posting therefore still gets the
    // old name reported, as before #2648; a native plugin keeps the
    // posting's identity, so its renames are clean.)
    if let Some((span, file_id)) = location
        && !state.pending_posting_errors.is_empty()
        && let Some(held) = state.pending_posting_errors.remove(&(file_id, span))
    {
        for pending in held {
            if pending.elided
                && !txn
                    .postings
                    .iter()
                    .any(|p| (p.file_id, p.span) == pending.posting || p.account == pending.account)
            {
                errors.push(pending.error);
            }
        }
    }

    // A transaction beancount's grammar discards (`Assets:A  1 $ USD`, an
    // invalid token in a posting) is built nowhere there: it checks no
    // balance for it, and its postings move no inventory, so a later
    // `balance` sees the account without them. Asked only where a parse
    // error is known to be in the transaction (casc3). The loader leaves
    // such a transaction out of the ledger it loads
    // (`rustledger_parser::directives_beancount_drops`, the same rule), so
    // this catches it on the surfaces that validate a parse directly (the
    // LSP's edited buffer).
    if holds_a_parse_error(&state.options, location)
        && dropped_by_beancount(&state.options, location)
    {
        return;
    }

    // Skip recomputation when booking already proved exact balance.
    // Interpolation computes that sum as a by-product, the same weights in
    // the same order (`rustledger_booking::Rollback::residual_zero`); the
    // drift guards (debug builds, and verify mode) recompute it here and
    // assert agreement.
    let booked_zero = state
        .booking
        .as_ref()
        .filter(|reuse| reuse.record.residual_zero(index));
    if let Some(reuse) = booked_zero {
        if reuse.checking {
            check_booked_zero_residual(txn);
        }
    } else {
        let before = errors.len();
        validate_transaction_balance(txn, errors);
        if errors.len() > before && kept_under_error_recovery(&state.options, location) {
            errors.truncate(before);
        }
    }

    // Update inventories with booking validation
    update_inventories(state, txn, errors);
}

/// Whether the transaction at `location` holds an invalid token, read from
/// its source text by the parser's own rule
/// ([`rustledger_parser::transaction_holds_invalid_token`]).
///
/// Such a transaction is kept under error recovery (#2932) with what recovery
/// could read of it, so a posting's price or cost after the invalid token is
/// gone (`1 HOOL <BOM>{2 USD}` keeps `1 HOOL`). beancount's grammar never
/// builds it, so it checks no balance there; a residual here would be an
/// artifact of the recovery, not a finding about the ledger, beside the parse
/// error already reported for the token (#2954). A transaction whose block a
/// line led by a mid-file BOM breaks into is one too: beancount discards that
/// statement whole, while here it keeps the postings above the line (#2956).
/// So it is for a parse error on the transaction's own lines, and for a line
/// right after it that builds no directive (#2987), which is why the line
/// after the span is read too ([`line_at`]).
/// The balance check asks this only once it has found a residual, so a
/// ledger that balances never reads its source here. `false` without a
/// location or without the text
/// ([`crate::SourceLines::with_text`]), where the residual is reported as
/// before.
fn kept_under_error_recovery(
    options: &crate::ValidationOptions,
    location: Option<(rustledger_parser::Span, u16)>,
) -> bool {
    directive_text(options, location)
        .is_some_and(|text| rustledger_parser::transaction_holds_invalid_token(&text))
}

/// Whether a parse error starts in the directive at `location` or on the line
/// after it (where beancount's statement may fail too, #2987; see
/// [`line_at`]). `false` where the parse errors' places were not given
/// ([`crate::SourceLines::with_parse_errors`]) or there is no location.
fn holds_a_parse_error(
    options: &crate::ValidationOptions,
    location: Option<(rustledger_parser::Span, u16)>,
) -> bool {
    let (Some((span, file_id)), Some(lines)) = (location, options.source_lines.as_ref()) else {
        return false;
    };
    match lines.parse_error_in(file_id, span.start()..span.end()) {
        Some(true) => true,
        Some(false) => {
            // Only read the line after when an error starts at its start or
            // later.
            lines.parse_error_in(file_id, span.end()..usize::MAX) == Some(true) && {
                let next = line_at(lines, file_id, span.end()).len();
                lines.parse_error_in(file_id, span.end()..span.end() + next.max(1)) == Some(true)
            }
        }
        None => false,
    }
}

/// Whether beancount discards the directive at `location`, read from its
/// source text ([`rustledger_parser::beancount_drops_directive`]): it builds
/// nothing there, so it checks nothing either. Asked only once a check has
/// found something. `false` without a location or without the text.
pub fn dropped_by_beancount(
    options: &crate::ValidationOptions,
    location: Option<(rustledger_parser::Span, u16)>,
) -> bool {
    directive_text(options, location)
        .is_some_and(|text| rustledger_parser::beancount_drops_directive(&text))
}

/// The text of the directive at `location` and the line after it
/// ([`line_at`]), if the source text is at hand.
fn directive_text(
    options: &crate::ValidationOptions,
    location: Option<(rustledger_parser::Span, u16)>,
) -> Option<String> {
    let (span, file_id) = location?;
    let lines = options.source_lines.as_ref()?;
    lines
        .text(file_id, span.start()..span.end())
        .map(|mut text| {
            text.push_str(&line_at(lines, file_id, span.end()));
            text
        })
}

/// The line of file `file_id` that starts at byte `start`, with its line
/// break, or as much of it as the text gives (none at the file's end).
///
/// A directive's span runs to the next directive's start, so a line after a
/// transaction that builds no directive (`2024-02-30 open Assets:B`, a date
/// that is no calendar date) is outside the span when nothing follows it;
/// beancount's statement fails at that line all the same (#2987), so the
/// parser's rule reads it too. Read in chunks, and a character at a time
/// where a chunk would run past the file's end or split a character, since
/// [`crate::SourceLines::text`] gives no slice it cannot cut there.
fn line_at(lines: &crate::SourceLines, file_id: u16, start: usize) -> String {
    const CHUNK: usize = 64;
    let mut line = String::new();
    let mut at = start;
    loop {
        let piece = lines
            .text(file_id, at..at + CHUNK)
            .or_else(|| (1..=4).find_map(|width| lines.text(file_id, at..at + width)));
        let Some(piece) = piece else {
            return line;
        };
        if let Some(end) = piece.find('\n') {
            line.push_str(&piece[..=end]);
            return line;
        }
        at += piece.len();
        line.push_str(&piece);
    }
}

/// Whether `txn.postings[i]` is the first posting in `txn` to its account.
/// A scan of the earlier postings: transactions have a handful, and this
/// allocates nothing.
fn first_posting_to_account(txn: &Transaction, i: usize) -> bool {
    let account = &txn.postings[i].account;
    !txn.postings[..i].iter().any(|p| &p.account == account)
}

/// Whether a posting has a source location to put a diagnostic on. A
/// synthesized posting does not, and its error stays on the transaction.
fn is_located(posting: &rustledger_core::Spanned<Posting>) -> bool {
    rustledger_core::is_source_file_id(posting.file_id)
        && posting.span != rustledger_core::Span::ZERO
}

/// Validate transaction structure.
/// Returns false if validation should stop (no postings to validate).
///
/// Note: Python beancount allows transactions with zero postings (metadata-only transactions).
/// Single-posting transactions are allowed structurally but will fail balance checking.
pub fn validate_transaction_structure(
    txn: &Transaction,
    errors: &mut Vec<ValidationError>,
) -> bool {
    if txn.postings.is_empty() {
        // Python beancount allows transactions with no postings (metadata-only).
        // No error, but skip further validation since there's nothing to validate.
        return false;
    }

    // Warn about single posting (structurally valid but will fail balance check).
    // Skip if the single posting has an explicit zero-cost spec — this indicates
    // the counterpart was interpolated to zero and removed during booking,
    // matching Python beancount behavior.
    let is_zero_cost_single = txn.postings.len() == 1
        && txn.postings[0].cost.as_ref().is_some_and(|c| {
            // Either per-unit or total carrying zero counts.
            c.number.clone().is_some_and(|cn| {
                cn.per_unit().is_some_and(|n| n.is_zero())
                    || cn.total().is_some_and(|n| n.is_zero())
            })
        });
    if txn.postings.len() == 1 && !is_zero_cost_single {
        errors.push(ValidationError::new(
            ErrorCode::SinglePosting,
            "Transaction has only one posting".to_string(),
            txn.date,
        ));
    }

    // Check for multiple missing amounts per currency (E3002).
    //
    // Interpolation solves one unknown per currency group, so two elided
    // postings are only ambiguous when they compete for the SAME residual.
    // The grouping comes from `rustledger_booking::elided_unknown_groups` --
    // the same function `interpolate` solves by -- rather than being re-derived
    // here. It cannot be eyeballed from the posting: a per-unit cost or price
    // redenominates the weight, so `HOOL {300.00 USD}` is an unknown in USD,
    // not in HOOL (#1911).
    //
    // This block previously grouped by the units currency and then summed
    // across every group, rejecting two elided postings that were in different
    // currencies entirely (#1914). The grouping was also never populated: the
    // hint used `as_amount()`, which is `None` for exactly the partial-units
    // postings the rule is about, so everything landed in one bucket.
    //
    // A fully-elided posting has no currency of its own, so it can absorb any
    // residual -- including one another unknown is already claiming. Beancount
    // refuses the combination outright ("CategorizationError"), and so do we.
    // The condition, and the posting it is reported on (beancount's: the last
    // fully-elided posting, else the first unknown of the crowded group), are
    // `rustledger_booking::ambiguous_elision`'s, which the booking surfaces
    // also ask so they do not report the same refusal again as a `BOOK`
    // "interpolation failed" (#2998).
    if let Some(ambiguity) = rustledger_booking::ambiguous_elision(txn) {
        let detail = ambiguity
            .crowded
            .iter()
            .map(|(c, n)| format!("{n} in {c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let message = if detail.is_empty() {
            format!(
                "Transaction has {} postings with missing amounts; at most one is allowed \
                 when any of them has no currency to interpolate in",
                ambiguity.unknowns
            )
        } else {
            format!(
                "Transaction has multiple postings with missing amounts in the same \
                 currency ({detail}); at most one per currency is allowed"
            )
        };
        let mut error = ValidationError::new(ErrorCode::MultipleInterpolation, message, txn.date);
        // On the posting itself when it has a source location (#2998);
        // a synthesized posting leaves the error on the transaction.
        if let Some(posting) = ambiguity.located_posting(txn) {
            error = error.at_location(posting);
        }
        errors.push(error);
    }

    // Check for negative cost amounts. One error per posting, even
    // when the spec is `PerUnitFromTotal` and carries both halves: by
    // `BookedCost`'s invariant `per_unit * |units| = total`, the two
    // values share sign, so reporting both would be two errors for
    // one underlying problem. Prefer the user-written value
    // (`total` for `PerUnitFromTotal`, since that's the literal
    // `{{ total }}` the user typed and what they can fix). Fall back
    // to per-unit for raw `PerUnit` specs.
    for posting in &txn.postings {
        if let Some(cost) = &posting.cost
            && let Some(cn) = cost.number.clone()
        {
            // Read-only destructure: the `BookedCost { total: value, .. }`
            // pattern pulls the user-written `total` out for the negative
            // check, but does NOT construct a new `BookedCost`. Do not
            // copy this pattern to *build* a `BookedCost` — that would
            // bypass the consistency invariant enforced by
            // `BookedCost::new` / `try_new`.
            // Compound carries two independently-signed components; take
            // the first negative one (per-unit checked first) so the
            // diagnostic names the offending part.
            let (label, value) = match cn {
                rustledger_core::CostNumber::PerUnit { value } => ("per-unit", value),
                rustledger_core::CostNumber::Total { value }
                | rustledger_core::CostNumber::PerUnitFromTotal(rustledger_core::BookedCost {
                    total: value,
                    ..
                }) => ("total", value),
                rustledger_core::CostNumber::Compound { per_unit, total } => {
                    if per_unit < Number::ZERO {
                        ("per-unit", per_unit)
                    } else {
                        ("total", total)
                    }
                }
            };
            // Zero units at a cost that states a number (E4006),
            // beancount's "Amount is zero" (`booking_full.interpolate_group`).
            // Only a written zero: an elided number has no amount here (this
            // runs before booking), and beancount drops a posting whose
            // units interpolate to zero. A cost with no number (`0 HOOL {}`)
            // is skipped by the `let` above, as beancount drops that posting
            // too. On the posting, where beancount reports it.
            if let Some(units) = posting.amount()
                && units.number.is_zero()
            {
                let mut error = ValidationError::new(
                    ErrorCode::ZeroUnitsAtCost,
                    format!(
                        "Amount is zero: \"{} {}\" held at a cost in posting to {}",
                        units.number, units.currency, posting.account
                    ),
                    txn.date,
                );
                if is_located(posting) {
                    error = error.at_location(posting);
                }
                errors.push(error);
            }
            if value < Number::ZERO {
                let units_str = posting.amount().map_or_else(
                    || "?".to_string(),
                    |a| format!("{} {}", a.number, a.currency),
                );
                let cost_currency = cost.currency.as_ref().map_or("?", |c| c.as_str());
                let mut error = ValidationError::new(
                    ErrorCode::NegativeCost,
                    format!(
                        "Cost is negative: {label} cost ({value} {cost_currency}) for {units_str} in posting to {}",
                        posting.account
                    ),
                    txn.date,
                );
                // On the posting, as beancount reports its "Cost is
                // negative"; it was on the transaction's first line.
                if is_located(posting) {
                    error = error.at_location(posting);
                }
                errors.push(error);
            }
        }
    }

    true
}

/// Validate that an account is open at transaction time and not closed.
pub fn validate_account_lifecycle(
    txn: &Transaction,
    posting: &Posting,
    account_state: &AccountState,
    errors: &mut Vec<ValidationError>,
) {
    lifecycle_errors(
        txn,
        posting,
        account_state.opened,
        account_state.closed,
        errors,
    );
}

/// The open/close date check behind [`validate_account_lifecycle`], on bare
/// dates so the early phase's provisional table can share it.
fn lifecycle_errors(
    txn: &Transaction,
    posting: &Posting,
    opened: NaiveDate,
    closed: Option<NaiveDate>,
    errors: &mut Vec<ValidationError>,
) {
    if txn.date < opened {
        errors.push(ValidationError::new(
            ErrorCode::AccountNotOpen,
            super::helpers::not_yet_open_message("Account", &posting.account, txn.date, opened),
            txn.date,
        ));
    }

    // A posting ON the close date is allowed: beancount walks the entries in
    // booking order, where a `close` sorts after every transaction of its
    // day, so the account is still active for them. Both phases register
    // every close before walking the transactions, so the order has to be
    // expressed as the date comparison: strictly after.
    if let Some(closed) = closed
        && txn.date > closed
    {
        errors.push(ValidationError::new(
            ErrorCode::AccountClosed,
            format!(
                "Posting to inactive account {} on {} (closed on {})",
                posting.account, txn.date, closed
            ),
            txn.date,
        ));
    }
}

/// Validate currency constraints and commodity declarations for a posting.
pub fn validate_posting_currency(
    state: &LedgerState,
    txn: &Transaction,
    posting: &Posting,
    account_state: &AccountState,
    errors: &mut Vec<ValidationError>,
) {
    let Some(units) = posting.amount() else {
        return;
    };

    // Check currency constraints
    if !account_state.currencies.is_empty() && !account_state.currencies.contains(&units.currency) {
        errors.push(ValidationError::new(
            ErrorCode::CurrencyNotAllowed,
            format!(
                "Invalid currency {} not allowed in account {}",
                units.currency, posting.account
            ),
            txn.date,
        ));
    }

    // Check commodity declaration
    if state.options.require_commodities && !state.commodities.contains(&units.currency) {
        errors.push(ValidationError::new(
            ErrorCode::UndeclaredCurrency,
            format!("Currency {} not declared", units.currency),
            txn.date,
        ));
    }
}

/// Each currency must have exactly zero residual after booking.
pub fn validate_transaction_balance(txn: &Transaction, errors: &mut Vec<ValidationError>) {
    // Skip balance checking if there are any empty cost specs (e.g., `{}`).
    // Empty cost specs will have their cost filled in by lot matching during booking,
    // and if there's no matching lot, that error will be reported separately.
    // This matches Python beancount behavior where booking runs before balance checking.
    let has_empty_cost_spec = txn.postings.iter().any(|p| {
        if let Some(cost) = &p.cost {
            cost.number.is_none()
        } else {
            false
        }
    });
    if has_empty_cost_spec {
        return;
    }

    // Same rule, other cause: a posting whose units interpolation never filled
    // in. The residual of a half-filled transaction is an artifact of the
    // failure, not a fact about the user's file — reporting it sends them
    // hunting for an imbalance that would not exist once the real error is
    // fixed.
    //
    // Unreachable from `rledger check`, whose pipeline books BEFORE Late
    // validation and drops failed transactions (`run_booking`'s
    // `failed_indices`), so every posting it sees is filled. The LSP used to
    // validate transactions whose booking failed, and without this reported
    // "does not balance: residual 1e29 USD" where `check` reported that the
    // posting amount could not be computed at all (#1863). It now leaves
    // them out of Late validation as `check` does (#2510), so this guard is
    // reached only by callers that validate an unbooked ledger.
    //
    // Returning silently is right ONLY because something else has already
    // spoken: `check` reports the booking error, and the LSP surfaces it
    // directly (`ErrorCode::for_booking_failure`). One case is not covered — a
    // post-booking plugin that emits a posting with no units. Nothing in-tree
    // does, and the plugin wire format permitting it is the deeper problem,
    // but such a transaction would now pass silently where it previously drew
    // a (misleading) E3001. Fixing it properly means the caller telling this
    // validator whether booking succeeded, rather than it inferring from the
    // postings.
    if txn.postings.iter().any(|p| p.amount().is_none()) {
        return;
    }

    for (currency, residual) in rustledger_booking::calculate_residual(txn) {
        if !residual.is_zero() {
            errors.push(ValidationError::new(
                ErrorCode::TransactionUnbalanced,
                format!("Transaction does not balance: residual {residual} {currency}"),
                txn.date,
            ));
        }
    }
}

/// Update inventories with booking validation for each posting.
///
/// Reductions are applied in textual order and augmentations after all of
/// them, the same walk as `BookingEngine::apply` (#2368). Booking classifies
/// each posting against the inventory as it stood before the transaction,
/// threaded with earlier REDUCTIONS only, so an augmentation earlier in the
/// transaction never turns a later posting into a reduction. Adding it first
/// would make `+10 X {100}` then `-20 X {100}` reduce 20 from 10 and fail,
/// where booking (and beancount) open a short of 10. The walk in
/// `BookingEngine::apply` documents the reasoning; change one and change the
/// other. Which of the two each posting is comes from booking's recorded
/// decision ([`rustledger_core::Posting::reduces`], #2390).
///
/// With booking's record (`crate::BookingReuse`) only the accounts whose
/// inventory the walk reads are replayed (`crate::TrackedAccounts`): booking's
/// engine made these same calls for every other account, in this order, and
/// refused every transaction one of them failed for, so here they could
/// report nothing. Debug builds replay those too, into a shadow, and assert
/// that they report nothing. Per-account inventories are independent (a
/// posting reads and writes only its own account's), so leaving some out
/// changes nothing in the others.
pub fn update_inventories(
    state: &mut LedgerState,
    txn: &Transaction,
    errors: &mut Vec<ValidationError>,
) {
    let LedgerState {
        accounts,
        inventories,
        inventory_accounts,
        options,
        booking,
        ..
    } = state;
    let default_method = options.default_booking_method;
    let Some(reuse) = booking else {
        apply_postings(
            inventories,
            inventory_accounts,
            accounts,
            default_method,
            txn,
            errors,
            |_| true,
        );
        return;
    };
    let crate::BookingReuse {
        tracked,
        shadow,
        shadow_index,
        checking,
        ..
    } = reuse;
    if !tracked.is_empty() {
        apply_postings(
            inventories,
            inventory_accounts,
            accounts,
            default_method,
            txn,
            errors,
            |account| tracked.tracks(account),
        );
    }
    // The drift guard (debug builds, and verify mode): what was skipped,
    // replayed as it used to be, must report nothing.
    if *checking {
        check_skipped_updates(shadow, shadow_index, accounts, default_method, txn, tracked);
    }
}

/// [`update_inventories`]' drift guard: the updates late skipped on
/// booking's record (`crate::BookingReuse`), replayed on its shadow
/// inventories, report nothing. Out of line, so the walk it guards keeps its
/// shape when the guard does not run.
#[cold]
#[inline(never)]
fn check_skipped_updates(
    shadow: &mut FxHashMap<rustledger_core::Account, Inventory>,
    shadow_index: &mut std::collections::BTreeSet<rustledger_core::Account>,
    accounts: &FxHashMap<rustledger_core::Account, crate::AccountState>,
    default_method: BookingMethod,
    txn: &Transaction,
    tracked: &mut crate::TrackedAccounts,
) {
    let mut skipped_errors = Vec::new();
    apply_postings(
        shadow,
        shadow_index,
        accounts,
        default_method,
        txn,
        &mut skipped_errors,
        |account| !tracked.tracks(account),
    );
    rustledger_core::verify_assert!(
        rustledger_core::fast_paths::FastPath::ValidateBookingReuse,
        skipped_errors.is_empty(),
        "an inventory update late skipped on booking's record would have \
         reported {skipped_errors:?} (the drift guard of crate::BookingReuse): \
         the transaction of {} {:?}\n  {txn:?}",
        txn.date,
        txn.narration.as_str()
    );
}

/// [`validate_transaction_late`]'s drift guard: a transaction booking
/// recorded as balanced exactly (`rustledger_booking::Rollback::residual_zero`)
/// has every currency's exact residual zero. Out of line, as above.
#[cold]
#[inline(never)]
fn check_booked_zero_residual(txn: &Transaction) {
    rustledger_core::verify_assert!(
        rustledger_core::fast_paths::FastPath::ValidateBookingReuse,
        rustledger_booking::calculate_residual(txn)
            .values()
            .all(rustledger_core::Number::is_zero),
        "booking recorded a zero residual the balance check does not find \
         (the drift guard of rustledger_booking::Rollback::residual_zero): \
         the transaction of {} {:?}\n  {txn:?}",
        txn.date,
        txn.narration.as_str()
    );
}

/// [`update_inventories`]' walk over the postings `replays` admits, against
/// the given inventories (the validator's own, or a debug shadow).
fn apply_postings(
    inventories: &mut FxHashMap<rustledger_core::Account, Inventory>,
    inventory_accounts: &mut std::collections::BTreeSet<rustledger_core::Account>,
    accounts: &FxHashMap<rustledger_core::Account, crate::AccountState>,
    default_method: BookingMethod,
    txn: &Transaction,
    errors: &mut Vec<ValidationError>,
    mut replays: impl FnMut(&rustledger_core::Account) -> bool,
) {
    let any_cost = txn.postings.iter().any(|p| p.cost.is_some());
    let mut deferred: smallvec::SmallVec<[(&Posting, &Amount); 8]> = smallvec::SmallVec::new();
    for posting in &txn.postings {
        let Some(units) = posting.amount() else {
            continue;
        };
        if !replays(&posting.account) {
            continue;
        }
        // An account with no `open` (reported as E1001) is booked under the
        // file's default method, as the booking engine books it.
        let booking_method = accounts
            .get(&posting.account)
            .map_or(default_method, |a| a.booking);
        // Every account is tracked, opened or not, as beancount sums every
        // posting: a balance or a pad on an unopened account reads it (#2896).
        let inv = crate::account_inventory(inventories, inventory_accounts, &posting.account);

        // Reduction vs augmentation — booking's decision, recorded on the
        // posting (#2390), exactly as `BookingEngine::apply` reads it. Asking
        // again of the booked posting, whose cost and date booking rewrote,
        // is how the consumers came to disagree with booking (#2368, #2384).
        // A posting booking never decided (standalone validation, or a
        // stream a plugin changed, whose decisions the loader forgets) is
        // asked of this inventory through `Inventory::is_booking_reduction`,
        // the one rule `book` asks, including the #1182 NONE gate.
        let is_reduction = posting.reduces(units, Some(inv), booking_method);

        if is_reduction {
            process_inventory_reduction(inv, posting, units, booking_method, txn, errors);
        } else if !any_cost {
            // No cost spec anywhere, so nothing can reduce and textual order
            // is `book`'s order; saves the second map lookup. Not for a
            // cost-less posting in general: `AVERAGE` pools cost-less
            // positions too, so adding one ahead of a sale moves its basis.
            process_inventory_addition(inv, posting, units, txn);
        } else {
            deferred.push((posting, units));
        }
    }

    for (posting, units) in deferred {
        let inv = crate::account_inventory(inventories, inventory_accounts, &posting.account);
        process_inventory_addition(inv, posting, units, txn);
    }
}

/// Process an inventory reduction (selling/removing units).
///
/// On pre-booked directives (the normal pipeline), every reduction posting has
/// a fully-resolved cost spec naming its lot, so `inv.reduce_booked()` is a
/// trivial exact match.
///
/// If the cost spec has no cost amount (booking failed or wasn't run), we skip
/// inventory processing entirely — booking already reported the error, and
/// re-running lot matching here would either double-report or diverge from the
/// booking engine's decisions.
pub fn process_inventory_reduction(
    inv: &mut Inventory,
    posting: &Posting,
    units: &Amount,
    booking_method: BookingMethod,
    txn: &Transaction,
    errors: &mut Vec<ValidationError>,
) {
    // Skip reductions whose cost spec has no cost amount (e.g., `{}`, `{2024-01-15}`,
    // `{"lot1"}`). These are unbooked postings where either:
    //   - Booking wasn't run (standalone validation), or
    //   - Booking failed and already reported the error (normal pipeline).
    // If booking succeeded, it would have filled in a per-unit cost
    // from the matched lot. Re-running lot matching here would
    // double-report or diverge from the booking engine's decisions.
    // This mirrors `validate_transaction_balance`, which also skips
    // balance checking when a posting has an unresolved cost.
    if let Some(cost) = &posting.cost
        && cost.number.is_none()
    {
        return;
    }

    match inv.reduce_booked(units, posting.cost.as_deref(), booking_method) {
        Ok(_) => {}
        Err(err) => {
            // On pre-booked directives, reduce() with a fully-specified cost
            // should not fail. If it does, report the error — this catches
            // bugs in the booking engine or standalone validation without booking.
            // Code from the canonical mapping (shared with the LSP); only the
            // CONTEXT string is local, since it draws on this posting.
            let code = ErrorCode::for_booking_error(&err);
            let context = match &err {
                rustledger_core::BookingError::InsufficientUnits { .. } => {
                    format!("currency: {}", units.currency)
                }
                rustledger_core::BookingError::AmbiguousMatch { .. } => {
                    "Specify cost, date, or label to disambiguate".to_string()
                }
                rustledger_core::BookingError::InvalidLotTotal
                | rustledger_core::BookingError::NoMatchingLot { .. }
                | rustledger_core::BookingError::CurrencyMismatch { .. }
                | rustledger_core::BookingError::MergeMismatch { .. }
                | rustledger_core::BookingError::MergeSpecMismatch { .. }
                | rustledger_core::BookingError::AverageSpecMismatch { .. }
                | rustledger_core::BookingError::AverageSpecDateOrLabel { .. } => {
                    format!("cost spec: {:?}", posting.cost)
                }
                rustledger_core::BookingError::ZeroQuantity { currency } => {
                    format!("currency: {currency}")
                }
            };
            errors.push(
                ValidationError::new(
                    code,
                    format!("{}", err.with_account(posting.account.clone())),
                    txn.date,
                )
                .with_context(context),
            );
        }
    }
}

/// Process an inventory addition (buying/adding units).
pub fn process_inventory_addition(
    inv: &mut Inventory,
    posting: &Posting,
    units: &Amount,
    txn: &Transaction,
) {
    let position =
        rustledger_core::Position::from_posting(units, posting.cost.as_deref(), txn.date);

    inv.add(position);
}

#[cfg(test)]
mod validator_comparison_tests {
    use super::*;
    use crate::AccountState;
    use rustledger_core::dec;

    fn d(y: i32, m: u32, day: u32) -> rustledger_core::NaiveDate {
        rustledger_core::naive_date(y, m, day).unwrap()
    }

    fn acct(opened: rustledger_core::NaiveDate) -> AccountState {
        AccountState {
            opened,
            closed: None,
            currencies: rustc_hash::FxHashSet::default(),
            booking: BookingMethod::default(),
        }
    }

    fn has(errs: &[ValidationError], code: ErrorCode) -> bool {
        errs.iter().any(|e| e.code == code)
    }

    // ---- validate_account_lifecycle: `txn.date < account_state.opened`

    #[test]
    fn lifecycle_posting_on_open_date_is_allowed() {
        // date == opened must NOT error. Kills `<` -> `<=` and `<` -> `==`
        // (both flag the open-date posting that the correct `<` allows).
        let a = acct(d(2024, 1, 1));
        let p = Posting::new("Assets:A", Amount::new(dec!(1), "USD"));
        let txn = Transaction::new(d(2024, 1, 1), "on open date");
        let mut errs = Vec::new();
        validate_account_lifecycle(&txn, &p, &a, &mut errs);
        assert!(
            !has(&errs, ErrorCode::AccountNotOpen),
            "a posting on the open date must be allowed: {errs:?}"
        );
    }

    #[test]
    fn lifecycle_posting_before_open_errors() {
        // date < opened must error. Kills `<` -> `==` (which would not flag
        // a strictly-before-open date).
        let a = acct(d(2024, 1, 10));
        let p = Posting::new("Assets:A", Amount::new(dec!(1), "USD"));
        let txn = Transaction::new(d(2024, 1, 1), "before open");
        let mut errs = Vec::new();
        validate_account_lifecycle(&txn, &p, &a, &mut errs);
        assert!(
            has(&errs, ErrorCode::AccountNotOpen),
            "a posting before the open date must error: {errs:?}"
        );
    }

    #[test]
    fn exact_residual_required_in_each_currency() {
        let txn = Transaction::new(d(2024, 1, 1), "different currencies")
            .with_synthesized_posting(Posting::new("Assets:A", Amount::new(dec!(0.001), "USD")))
            .with_synthesized_posting(Posting::new("Assets:B", Amount::new(dec!(-0.001), "EUR")));
        let mut errors = Vec::new();
        validate_transaction_balance(&txn, &mut errors);
        assert_eq!(errors.len(), 2);
        assert!(
            errors
                .iter()
                .all(|e| e.code == ErrorCode::TransactionUnbalanced)
        );
    }

    fn cost_posting(cost: Number) -> Posting {
        Posting::new("Assets:Stock", Amount::new(dec!(10), "STK")).with_cost(
            rustledger_core::CostSpec::empty()
                .with_number(rustledger_core::CostNumber::PerUnit { value: cost })
                .with_currency("USD"),
        )
    }

    #[test]
    fn structure_zero_cost_is_not_negative() {
        // A zero cost must NOT raise NegativeCost. Kills `<` -> `<=`.
        let txn = Transaction::new(d(2024, 1, 1), "zero cost")
            .with_synthesized_posting(cost_posting(dec!(0)));
        let mut errs = Vec::new();
        validate_transaction_structure(&txn, &mut errs);
        assert!(
            !has(&errs, ErrorCode::NegativeCost),
            "a zero cost is not negative: {errs:?}"
        );
    }

    #[test]
    fn structure_negative_cost_errors() {
        let txn = Transaction::new(d(2024, 1, 1), "neg cost")
            .with_synthesized_posting(cost_posting(dec!(-5)));
        let mut errs = Vec::new();
        validate_transaction_structure(&txn, &mut errs);
        assert!(
            has(&errs, ErrorCode::NegativeCost),
            "a negative cost must error: {errs:?}"
        );
    }

    /// Zero units at a cost with a number is beancount's "Amount is zero"
    /// (E4006); zero units at a cost with no number (`{}`) or at a price
    /// only are not, as in beancount (bean-check 3.2.3).
    #[test]
    fn test_validate_transaction_structure_zero_units_at_cost() {
        let at_cost = |units: Number, spec: rustledger_core::CostSpec| {
            Transaction::new(d(2024, 1, 1), "zero").with_synthesized_posting(
                Posting::new("Assets:Stock", Amount::new(units, "STK")).with_cost(spec),
            )
        };
        let per_unit = |v: Number| {
            rustledger_core::CostSpec::empty()
                .with_number(rustledger_core::CostNumber::PerUnit { value: v })
                .with_currency("USD")
        };
        for (label, txn, expected) in [
            (
                "zero units at 10 USD",
                at_cost(dec!(0), per_unit(dec!(10))),
                true,
            ),
            (
                "zero units at zero cost",
                at_cost(dec!(0), per_unit(dec!(0))),
                true,
            ),
            (
                "zero units, empty cost",
                at_cost(dec!(0), rustledger_core::CostSpec::empty()),
                false,
            ),
            (
                "ten units at 10 USD",
                at_cost(dec!(10), per_unit(dec!(10))),
                false,
            ),
            (
                "zero units at a price",
                Transaction::new(d(2024, 1, 1), "zero").with_synthesized_posting(
                    Posting::new("Assets:Stock", Amount::new(dec!(0), "STK")).with_price(
                        rustledger_core::PriceAnnotation::unit(Amount::new(dec!(10), "USD")),
                    ),
                ),
                false,
            ),
        ] {
            let mut errs = Vec::new();
            validate_transaction_structure(&txn, &mut errs);
            assert_eq!(
                has(&errs, ErrorCode::ZeroUnitsAtCost),
                expected,
                "{label}: {errs:?}"
            );
        }
    }
}

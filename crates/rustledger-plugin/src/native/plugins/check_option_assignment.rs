//! Check that assigned short options fold the premium into the stock leg.
//!
//! When a short option is assigned, the premium is not a separate gain. For
//! a short put, the stock's basis is strike × shares − premium. For a short
//! call, the sale proceeds are strike × shares + premium. This plugin checks
//! that the stock leg of an assignment says so.
//!
//! An **assignment** is a transaction that reduces a short position in an
//! OCC option (see [`super::option_symbol`]) and also moves the option's
//! root commodity — stock units rise for a put, fall for a call. Ordinary
//! closes, long options, cash-settled index options, and assignments split
//! across two transactions are not checked.
//!
//! The plugin runs after booking, so a closing `{}` posting carries the cost
//! of the lot it closed — the premium. Each assignment gets at most one
//! error, from the first rule that fails:
//!
//! 1. Stock units = 100 × contracts.
//! 2. The option leg realizes no gain (no price, or a price equal to cost).
//! 3. Check stock basis (put) or proceeds (call) exactly across all lots,
//!    accounting for the commission. A put's stock leg
//!    needs a cost, and a call's a price; a call that opens a short stock
//!    position (no stock held in that account before) may give its
//!    proceeds as the short lot's cost instead.
//!
//! With a commission the entry settles beyond the strike value, and rule 3
//! then accepts the range "fee expensed to fee folded" — but only when the
//! entry is plainly one assignment and its cash is an independent witness
//! (#2732): exactly one closing group, every cash posting written rather
//! than booking-interpolated, and no posting carrying a cost or price
//! unless it is in the root commodity or one of the group's own contracts
//! (#2746). The fee the window allows is
//! the one the entry's cash proves it moved. Fees paid to acquire
//! capitalize into basis (26 CFR §1.263(a)-4(c)(1)(i), (b)(1)(v),
//! (e)(4)(iii)(B)); selling costs reduce the amount realized
//! (§1.263(a)-1(e)(1)). When a guard fails, or there is no cash to measure
//! a fee from, the exact figure is required: the safe direction, since at
//! worst a fee-folded ledger gets flagged.
//!
//! Three things this window knowingly misses. An explicitly typed cash
//! amount that is wrong by exactly the basis error still passes (only
//! booking-interpolated cash forces the fallback); a `balance` assertion
//! is what catches that. And a ledger whose basis matches its 1099-B —
//! which carries the commission on the option's *opening* trade too — is
//! flagged when it expensed that opening fee: a false alarm against the
//! books, not a missed error. And every root-commodity posting counts as
//! a group leg: rule 1 catches extra shares, but a buy and a sell of the
//! root beside the assignment that cancel out still let the window open
//! (#2746).
//!
//! Puts and calls on one root are separate assignments, so a put assigned
//! beside a call bought back in the same entry is still checked. Same-day
//! entries are taken in beancount's `entry_sortkey` order (date, type,
//! line number). The plugin reads no config: a non-blank config string
//! gives one warning.
//!
//! beancount-options has the Python counterpart (rustledger/beancount-options#4)
//! and both report the same thing. Two details are documented in its README
//! (`### Configuration`) instead of matched: its config notice is an error
//! (beancount has no warnings), and amounts past `Decimal`'s range are
//! checked rather than reported unchecked. One more differs for now: an
//! assignment entry that trades a second option of the same root and right
//! (#2746) gets the exact rule here, until beancount-options mirrors the
//! fix (rustledger/beancount-options#6).
//!
//! The plugin only reports: every directive is kept and nothing is inserted.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use rustledger_core::Number;

use crate::types::{
    CostNumberData, DirectiveData, PluginAccountTypes, PluginError, PluginInput, PluginOp,
    PluginOutput, PostingData, PriceAnnotationView,
};

use super::super::{NativePlugin, RegularPlugin};
use super::option_symbol::{OptionRight, config_is_set, parse_occ};

/// Shares delivered per standard equity option contract.
const SHARES_PER_CONTRACT: u32 = 100;

/// Plugin that checks the stock leg of short-option assignments.
pub struct CheckOptionAssignmentPlugin;

/// Parse a posting's units as a number.
fn units_of(posting: &PostingData) -> Option<Number> {
    Number::from_str(&posting.units.as_ref()?.number).ok()
}

/// Total cost of a posting's units, as a positive number.
fn cost_total(posting: &PostingData, units: Number) -> Option<Number> {
    let parse = |s: &str| Number::from_str(s).ok();
    let number = posting.cost.as_ref()?.number.as_ref()?;
    let total = match number {
        CostNumberData::PerUnit { value } => parse(value)? * units,
        CostNumberData::Total { value } | CostNumberData::PerUnitFromTotal { total: value, .. } => {
            parse(value)?
        }
        CostNumberData::Compound { per_unit, total } => parse(per_unit)? * units + parse(total)?,
    };
    Some(total.abs())
}

/// Total price of a posting's units, as a positive number.
fn price_total(posting: &PostingData, units: Number) -> Option<Number> {
    let parse = |s: &str| Number::from_str(s).ok();
    let total = match posting.price.as_ref()?.view() {
        PriceAnnotationView::Unit(a) => parse(&a.number)? * units,
        PriceAnnotationView::Total(a) => parse(&a.number)?,
        PriceAnnotationView::UnitIncomplete { .. }
        | PriceAnnotationView::TotalIncomplete { .. } => return None,
    };
    Some(total.abs())
}

/// Whether `account` is under one of the two cash roots the ledger
/// configured. Equity is excluded: a settlement's cash belongs on the
/// balance sheet's cash side (#2732).
fn is_cash_account(account: &str, account_types: &PluginAccountTypes) -> bool {
    let root = account.split(':').next().unwrap_or(account);
    root == account_types.assets || root == account_types.liabilities
}

/// Whether `posting` is one of the entry's cash postings for the fee
/// window: no cost, no price, in `currency`, on an Assets or Liabilities
/// account (#2732).
fn is_cash_posting(
    posting: &PostingData,
    currency: &str,
    account_types: &PluginAccountTypes,
) -> bool {
    posting.cost.is_none()
        && posting.price.is_none()
        && posting
            .units
            .as_ref()
            .is_some_and(|u| u.currency == currency)
        && is_cash_account(&posting.account, account_types)
}

/// The commission the entry's cash proves it moved, floored at 0 (#2732).
///
/// Widens rule 3 from the exact figure to the range "fee expensed to fee
/// folded", but only when the cash is an independent witness and the entry
/// is one assignment, the two guards accepted in #2555: exactly one
/// closing group; every cash posting written (a booking-interpolated
/// figure is filled from the very residual this would measure); and no
/// posting carrying a cost or price unless its units are the root or one
/// of `symbols`, the group's own contracts (a sweep purchase, a
/// foreign-currency settlement priced with `@`, or a second option trade,
/// even one of the same root and right, would all move the cash). Any
/// guard failing, a missing cost currency, or missing amounts
/// gives 0: the exact rule, the safe direction, since at worst a
/// fee-folded ledger gets flagged.
///
/// What the third guard does not reject: every posting in the root
/// commodity counts as a group leg, whether or not it belongs to the
/// assignment. A second root trade that changes the net share count never
/// reaches this (rule 1 flags it first), but root postings beside the
/// assignment that cancel each other out (a buy and a sell of the root in
/// the same entry, leaving the net at 100 × contracts) pass the guard and
/// can widen the window (#2746).
fn commission(
    postings: &[PostingData],
    root: &str,
    symbols: &[String],
    right: OptionRight,
    currency: Option<&str>,
    strike_value: Number,
    one_assignment: bool,
    account_types: &PluginAccountTypes,
) -> Number {
    let Some(currency) = currency else {
        return Number::ZERO;
    };
    if !one_assignment {
        return Number::ZERO;
    }
    for posting in postings {
        if posting.cost.is_none() && posting.price.is_none() {
            continue;
        }
        // The group's own contracts, not any option of the same root and
        // right: a second such trade in the entry would pass and its
        // premium widen the window (#2746). Stricter than the Python
        // counterpart for now: rustledger/beancount-options has the
        // identical old predicate, until it mirrors the fix
        // (rustledger/beancount-options#6).
        let group_leg = posting
            .units
            .as_ref()
            .is_some_and(|u| u.currency == root || symbols.contains(&u.currency));
        if !group_leg {
            return Number::ZERO;
        }
    }
    let mut cash = Some(Number::ZERO);
    for posting in postings {
        if !is_cash_posting(posting, currency, account_types) {
            continue;
        }
        if posting.is_interpolated() {
            return Number::ZERO;
        }
        let number = posting
            .units
            .as_ref()
            .and_then(|u| Number::from_str(&u.number).ok());
        cash = cash.zip(number).map(|(c, n)| c + n);
    }
    let Some(cash) = cash else {
        return Number::ZERO;
    };
    let fee = match right {
        OptionRight::Put => -cash - strike_value,
        OptionRight::Call => strike_value - cash,
    };
    fee.max(Number::ZERO)
}

/// Option legs of one transaction that close short contracts of one right
/// on one underlying.
#[derive(Default)]
struct Closing {
    symbols: Vec<String>,
    contracts: Number,
    /// Σ strike × shares.
    strike_value: Number,
    premium: Number,
    /// Σ price and Σ cost of the option legs that carry a price.
    priced: Number,
    priced_cost: Number,
    premium_realized: bool,
    /// Distinct strikes among the closed contracts.
    strikes: Vec<Number>,
    currency: Option<String>,
}

impl Closing {
    /// Add one priced or unpriced leg of an option closing.
    fn add(&mut self, units: Number, strike: Number, premium: Number, price: Option<Number>) {
        let shares = Number::from(SHARES_PER_CONTRACT);
        self.contracts += &units;
        self.strike_value += strike * units * shares;
        self.premium += &premium;
        if let Some(price) = price {
            self.premium_realized |= premium != price;
            self.priced += price;
            self.priced_cost += premium;
        }
    }
}

type Positions = BTreeMap<(String, String), Number>;

impl NativePlugin for CheckOptionAssignmentPlugin {
    fn name(&self) -> &'static str {
        "check_option_assignment"
    }

    fn description(&self) -> &'static str {
        "Check that assigned short options fold the premium into the stock leg"
    }

    fn process(&self, input: PluginInput) -> PluginOutput {
        let mut errors = Vec::new();
        if config_is_set(input.config.as_deref()) {
            errors.push(PluginError::warning(
                "check_option_assignment: the config is ignored; this plugin has no options",
            ));
        }
        let ops = (0..input.directives.len()).map(PluginOp::Keep).collect();

        // The option symbols and their roots: the only commodities tracked.
        let mut tracked: BTreeSet<&str> = BTreeSet::new();
        for d in &input.directives {
            let DirectiveData::Transaction(txn) = &d.data else {
                continue;
            };
            for units in txn.postings.iter().filter_map(|p| p.units.as_ref()) {
                if let Some(occ) = parse_occ(&units.currency) {
                    tracked.insert(units.currency.as_str());
                    if let Some(root) = txn
                        .postings
                        .iter()
                        .filter_map(|p| p.units.as_ref())
                        .find(|u| u.currency == occ.root)
                    {
                        tracked.insert(root.currency.as_str());
                    }
                }
            }
        }
        if tracked.is_empty() {
            return PluginOutput { ops, errors };
        }

        // Walk directives in beancount's `entry_sortkey` order (date, type,
        // line). The loader keeps file order for same-day entries; beancount
        // does not.
        let mut order: Vec<usize> = (0..input.directives.len()).collect();
        order.sort_by(|&a, &b| {
            input.directives[a]
                .sort_key()
                .cmp(&input.directives[b].sort_key())
        });

        let shares_per_contract = Number::from(SHARES_PER_CONTRACT);
        let mut net: Positions = BTreeMap::new();

        for &i in &order {
            let wrapper = &input.directives[i];
            let DirectiveData::Transaction(txn) = &wrapper.data else {
                continue;
            };
            let held = |account: &str, commodity: &str| {
                net.get(&(account.to_string(), commodity.to_string()))
                    .cloned()
                    .unwrap_or_default()
            };

            // Option legs that close short contracts, by underlying and right.
            let mut closings: BTreeMap<(String, OptionRight), Closing> = BTreeMap::new();
            for posting in &txn.postings {
                let Some(units) = units_of(posting) else {
                    continue;
                };
                let symbol = &posting.units.as_ref().expect("units parsed").currency;
                let Some(occ) = parse_occ(symbol) else {
                    continue;
                };
                let position = held(&posting.account, symbol);
                if position >= Number::ZERO || units <= Number::ZERO {
                    continue;
                }
                let Some(premium) = cost_total(posting, units.clone()) else {
                    continue;
                };
                let price = price_total(posting, units.clone());
                let c = closings.entry((occ.root.clone(), occ.right)).or_default();
                if !c.symbols.contains(symbol) {
                    c.symbols.push(symbol.clone());
                }
                if !c.strikes.contains(&occ.strike) {
                    c.strikes.push(occ.strike.clone());
                }
                c.currency = c
                    .currency
                    .take()
                    .or_else(|| posting.cost.as_ref().and_then(|k| k.currency.clone()));
                c.add(units, occ.strike, premium, price);
            }

            for ((root, right), c) in &closings {
                if let Some(message) = check(
                    root,
                    *right,
                    c,
                    &txn.postings,
                    &held,
                    shares_per_contract.clone(),
                    closings.len() == 1,
                    &input.options.account_types,
                ) {
                    let mut error = PluginError::error(message);
                    if let (Some(file), Some(line)) = (&wrapper.filename, wrapper.lineno) {
                        error = error.at(file.clone(), line);
                    }
                    errors.push(error);
                }
            }

            // Apply this transaction's tracked legs to the running positions.
            for posting in &txn.postings {
                let Some(units) = units_of(posting) else {
                    continue;
                };
                let commodity = &posting.units.as_ref().expect("units parsed").currency;
                if tracked.contains(commodity.as_str()) {
                    *net.entry((posting.account.clone(), commodity.clone()))
                        .or_default() += units;
                }
            }
        }

        PluginOutput { ops, errors }
    }
}

/// The first failed assignment rule, if any.
fn check(
    root: &str,
    right: OptionRight,
    c: &Closing,
    postings: &[PostingData],
    held: &impl Fn(&str, &str) -> Number,
    shares_per_contract: Number,
    one_assignment: bool,
    account_types: &PluginAccountTypes,
) -> Option<String> {
    let stock: Vec<(&PostingData, Number)> = postings
        .iter()
        .filter(|p| p.units.as_ref().is_some_and(|u| u.currency == root))
        .filter_map(|p| units_of(p).map(|u| (p, u)))
        .collect();
    let stock_units: Number = stock.iter().map(|(_, u)| u.clone()).sum();
    let assigned = match right {
        OptionRight::Put => stock_units > Number::ZERO,
        OptionRight::Call => stock_units < Number::ZERO,
    };
    if !assigned {
        return None;
    }

    let label = c.symbols.join(", ");
    let currency = c.currency.clone().unwrap_or_default();
    let shares = stock_units.abs();
    let contracts = c.contracts.clone();
    let expected_shares = &contracts * shares_per_contract;
    if shares != expected_shares {
        return Some(format!(
            "{label} assignment: {} contract(s) but {} {root}; expected {}",
            contracts.normalize(),
            shares.normalize(),
            expected_shares.normalize()
        ));
    }
    let (priced, priced_cost) = (&c.priced, &c.priced_cost);
    if c.premium_realized {
        return Some(format!(
            "{label} assignment: option leg priced at {priced:.2} {currency}, not its cost {priced_cost:.2} {currency}; close it at cost and fold the premium into the {root} leg"
        ));
    }

    let (strike_value, premium) = (c.strike_value.clone(), c.premium.clone());
    let breakdown_strike = if c.strikes.len() == 1 {
        format!("strike {} × {}", c.strikes[0], expected_shares.normalize())
    } else {
        format!("strike value {strike_value:.2}")
    };
    // A commission can be expensed or included in the basis. No rounding allowance.
    let fee = commission(
        postings,
        root,
        &c.symbols,
        right,
        c.currency.as_deref(),
        strike_value.clone(),
        one_assignment,
        account_types,
    );
    // The fee widens only the side it can move: a put's basis may carry
    // it, a call's proceeds may lose it.
    let outside = |actual: Number, expected: Number| {
        let (lo, hi) = match right {
            OptionRight::Put => (expected.clone(), expected + &fee),
            OptionRight::Call => (&expected - &fee, expected),
        };
        actual < lo || actual > hi
    };
    match right {
        OptionRight::Put => {
            let expected = &strike_value - &premium;
            match stock
                .iter()
                .map(|(p, u)| cost_total(p, u.clone()))
                .sum::<Option<Number>>()
            {
                None => Some(format!(
                    "{label} assignment: {root} purchase has no cost; expected basis {expected:.2} {currency}"
                )),
                Some(basis) => match outside(basis.clone(), expected.clone()) {
                    false => None,
                    true => Some(if fee > Number::ZERO {
                        let window_hi = &expected + &fee;
                        format!(
                            "{label} assignment: {root} basis {basis:.2} {currency}, expected {expected:.2} to {window_hi:.2} {currency} ({breakdown_strike} − premium {premium:.2}, + up to {fee:.2} in fees)"
                        )
                    } else {
                        format!(
                            "{label} assignment: {root} basis {basis:.2} {currency}, expected {expected:.2} {currency} ({breakdown_strike} − premium {premium:.2})"
                        )
                    }),
                },
            }
        }
        OptionRight::Call => {
            let expected = &strike_value + &premium;
            // A sale with no price that opens (or extends) a short position
            // gives its proceeds as the short lot's cost.
            let proceeds = stock.iter().map(|(p, u)| match price_total(p, u.clone()) {
                None if p.cost.is_some() && held(&p.account, root) <= Number::ZERO => {
                    cost_total(p, u.clone())
                }
                total => total,
            });
            match proceeds.sum::<Option<Number>>() {
                None => Some(format!(
                    "{label} assignment: {root} sale has no price; expected proceeds {expected:.2} {currency}"
                )),
                Some(proceeds) => match outside(proceeds.clone(), expected.clone()) {
                    false => None,
                    true => Some(if fee > Number::ZERO {
                        let window_lo = &expected - &fee;
                        format!(
                            "{label} assignment: {root} proceeds {proceeds:.2} {currency}, expected {window_lo:.2} to {expected:.2} {currency} ({breakdown_strike} + premium {premium:.2}, − up to {fee:.2} in fees)"
                        )
                    } else {
                        format!(
                            "{label} assignment: {root} proceeds {proceeds:.2} {currency}, expected {expected:.2} {currency} ({breakdown_strike} + premium {premium:.2})"
                        )
                    }),
                },
            }
        }
    }
}

impl RegularPlugin for CheckOptionAssignmentPlugin {}

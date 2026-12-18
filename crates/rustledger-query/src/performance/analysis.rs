//! Transaction economics from original postings. No selected accounts,
//! security filters, market prices or reporting currencies enter this module.
mod settlement;

use super::{
    Payment, Request,
    classification::{cash_symbol, category_for},
};
use rustledger_core::{Amount, Number, Posting, Transaction, is_subaccount_or_equal};
use rustledger_returns::{AccountRole, Scope};
use std::collections::BTreeMap;

pub(super) struct Rules<'a> {
    pub(super) parent: &'a Scope,
    groups: &'a BTreeMap<String, String>,
    categories: [(&'static str, &'a [String]); 6],
    cash: &'a [String],
}

impl Request {
    pub(super) fn rules<'a>(
        &'a self,
        parent: &'a Scope,
        groups: &'a BTreeMap<String, String>,
    ) -> Rules<'a> {
        Rules {
            parent,
            groups,
            categories: self.categories(),
            cash: &self.cash,
        }
    }
}

#[derive(Clone)]
pub(super) struct Fact<'a> {
    pub(super) index: usize,
    pub(super) related: Vec<usize>,
    pub(super) payments: Vec<Payment>,
    pub(super) posting: &'a Posting,
    pub(super) units: Amount,
    pub(super) category: Option<&'static str>,
    pub(super) movement: Option<usize>,
    pub(super) execution: Option<Amount>,
    pub(super) basis: Option<Amount>,
    pub(super) gain_for: Option<usize>,
    pub(super) derived: bool,
    pub(super) charge_payment: Option<Amount>,
    pub(super) fee_payer: Option<usize>,
}

impl Fact<'_> {
    pub(super) fn sale(&self) -> bool {
        self.movement.is_none() && self.basis.is_some() && self.units.number < Number::ZERO
    }
    fn unpriced_sale(&self) -> bool {
        self.sale() && self.execution.is_none()
    }
    pub(super) fn weight(&self) -> &Amount {
        self.basis
            .as_ref()
            .or(self.execution.as_ref())
            .unwrap_or(&self.units)
    }
    pub(super) fn charge(&self) -> bool {
        matches!(self.category, Some("fee" | "tax"))
    }
}

/// Each allocation contains the actual settlement units and the share
/// of the original posting they settle. No reporting prices enter here.
pub(super) struct Allocation {
    pub(super) share: Number,
    pub(super) amount: Amount,
    pub(super) sources: Vec<usize>,
    pub(super) payments: Vec<Payment>,
}

pub(super) struct Exchange {
    pub(super) fills: Vec<usize>,
    pub(super) funding: Vec<(usize, Vec<Allocation>)>,
    pub(super) trade: bool,
}

pub(super) struct Analysis<'a> {
    pub(super) facts: Vec<Fact<'a>>,
    pub(super) exchanges: Vec<Exchange>,
    pub(super) linked: bool,
    pub(super) ambiguous_gains: Vec<Vec<usize>>,
    pub(super) unresolved_charges: Vec<(Vec<usize>, Vec<usize>)>,
}

impl Rules<'_> {
    pub(super) fn analyze<'a>(&self, tx: &'a Transaction) -> Result<Analysis<'a>, String> {
        let linked = tx.meta.contains_key("transfer_key");
        let cash = |s: &str| cash_symbol(s, self.cash);
        let mut facts = Vec::with_capacity(tx.postings.len());
        for (i, p) in tx.postings.iter().enumerate() {
            let units = p
                .amount()
                .ok_or_else(|| format!("unresolved amount on {} in {}", tx.date, p.account))?;
            let category = if self.parent.classify(p.account.as_str()) == AccountRole::Income {
                category_for(self.categories, p.account.as_str())
            } else {
                None
            };
            if let Some(price) = p.price.as_ref().and_then(|price| price.amount())
                && cash(units.currency.as_str())
                && cash(price.currency.as_str())
                && price.number <= Number::ZERO
            {
                return Err(format!(
                    "nonpositive exchange rate for {}/{} on {}",
                    units.currency, price.currency, tx.date
                ));
            }
            facts.push(Fact {
                index: i,
                payments: Vec::new(),
                related: if linked { vec![i ^ 1] } else { Vec::new() },
                posting: p,
                units: units.clone(),
                category,
                movement: linked.then_some(i / 2),
                basis: p
                    .cost
                    .as_ref()
                    .and_then(|_| rustledger_booking::posting_weight(p)),
                execution: consideration(p, units),
                gain_for: None,
                derived: false,
                charge_payment: None,
                fee_payer: None,
            });
        }
        let mut analysis = Analysis {
            facts,
            exchanges: Vec::new(),
            linked,
            ambiguous_gains: Vec::new(),
            unresolved_charges: Vec::new(),
        };
        if !linked {
            analysis.classify_movements();
            settlement::normalize_conversion(&mut analysis.facts, cash)?;
            resolve_sale(&mut analysis.facts);
            if self
                .categories
                .iter()
                .any(|(name, prefixes)| *name == "gain" && !prefixes.is_empty())
            {
                analysis.reconcile_gains(self.groups);
            }
        }
        analysis.settle_payments(cash)?;
        Ok(analysis)
    }
}

impl<'a> Analysis<'a> {
    // A gain belongs to a disposal in the same currency. An unresolved
    // subdivision matters only when the boundary cuts this particular set.
    fn reconcile_gains(&mut self, groups: &BTreeMap<String, String>) {
        let mut sales = BTreeMap::<_, Vec<usize>>::new();
        for (i, l) in self.facts.iter().enumerate().filter(|(_, l)| l.sale()) {
            sales
                .entry(l.weight().currency.clone())
                .or_default()
                .push(i);
        }
        for (currency, indices) in sales {
            let rows: Vec<_> = self
                .facts
                .iter()
                .enumerate()
                .filter(|(_, l)| l.category == Some("gain") && l.units.currency == currency)
                .map(|(i, _)| i)
                .collect();
            // The aggregate is known even if individual executions are not.
            for &i in &rows {
                self.facts[i].gain_for = Some(indices[0]);
                self.facts[i].related.extend_from_slice(&indices);
            }
            if indices.len() == 1 {
                continue;
            }
            if let Some(pieces) = self.gain_pieces(&indices, &rows, groups) {
                for i in rows {
                    self.facts[i].units.number = Number::ZERO;
                }
                self.facts.extend(pieces);
            } else {
                self.ambiguous_gains.push(indices);
            }
        }
    }

    fn gain_pieces(
        &self,
        sales: &[usize],
        rows: &[usize],
        groups: &BTreeMap<String, String>,
    ) -> Option<Vec<Fact<'a>>> {
        let currency = &self.facts[sales[0]].weight().currency;
        let gains = sales
            .iter()
            .map(|&i| {
                let sale = &self.facts[i];
                let price = sale.execution.as_ref()?;
                (&price.currency == currency).then(|| &price.number - &sale.weight().number)
            })
            .collect::<Option<Vec<_>>>()?;
        let booked = rows
            .iter()
            .map(|&i| &self.facts[i].units.number)
            .sum::<Number>();
        if booked != gains.iter().sum::<Number>() {
            return None;
        }
        let group = |i: usize| {
            let account = self.facts[i].posting.account.as_str();
            groups
                .iter()
                .filter(|(root, _)| is_subaccount_or_equal(account, root))
                .max_by_key(|(root, _)| root.len())
                .map(|(_, name)| name)
        };
        let mut available: Vec<_> = rows
            .iter()
            .copied()
            .filter(|&i| !self.facts[i].units.number.is_zero())
            .collect();
        let same_account = |items: &[usize]| {
            items
                .iter()
                .all(|&i| self.facts[i].posting.account == self.facts[items[0]].posting.account)
        };
        let combined = same_account(&available);
        let mut pieces = Vec::new();
        // Reserve matching tagged pairs before consuming untagged evidence.
        let mut ordered: Vec<_> = sales.iter().copied().zip(gains).collect();
        ordered.sort_by_key(|(sale, gain)| {
            !group(*sale).is_some_and(|name| {
                available
                    .iter()
                    .any(|&i| group(i) == Some(name) && self.facts[i].units.number == *gain)
            })
        });
        for (sale, gain) in ordered {
            if gain.is_zero() {
                continue;
            }
            let mut matching: Vec<_> = available
                .iter()
                .copied()
                .filter(|&i| self.facts[i].units.number == gain)
                .collect();
            if !same_account(&matching) {
                let name = group(sale)?;
                matching.retain(|&i| group(i) == Some(name));
                if !same_account(&matching) {
                    return None;
                }
            }
            let direct = matching.first().copied();
            let source = if let Some(i) = direct {
                available.retain(|&j| j != i);
                Some(i)
            } else if combined {
                // A single zero posting and an omitted posting carry the
                // same information. Neither books the individual gains.
                rows.iter()
                    .copied()
                    .find(|&i| !self.facts[i].units.number.is_zero())
            } else {
                return None;
            };
            let mut piece = self.facts[source.unwrap_or(sale)].clone();
            piece.units = Amount::new(gain, currency.clone());
            piece.category = Some("gain");
            piece.basis = None;
            piece.execution = None;
            piece.gain_for = Some(sale);
            piece.derived = direct.is_none();
            piece.related.clear();
            piece.related.push(sale);
            if piece.derived {
                piece.related.extend_from_slice(rows);
            }
            piece.related.sort_unstable();
            piece.related.dedup();
            pieces.push(piece);
        }
        if !combined && !available.is_empty() {
            return None;
        }
        Some(pieces)
    }
}

// Separate a combined transfer debit when the principal, charge and
// payer are determined by the unpriced units alone. Preserve the journal
// index on both parts, including when a statement uses several debits.
impl Analysis<'_> {
    fn classify_movements(&mut self) {
        let legs = &mut self.facts;
        // Cancel exact reversals before comparing amounts across accounts.
        // Leave genuine gross receipts and itemized debits intact.
        let mut offsets = BTreeMap::<_, Vec<usize>>::new();
        for (i, l) in legs.iter().enumerate() {
            if l.category.is_none() && l.basis.is_none() && l.execution.is_none() {
                offsets
                    .entry((l.posting.account.as_str(), l.units.currency.clone()))
                    .or_default()
                    .push(i);
            }
        }
        for rows in offsets.into_values().filter(|v| v.len() > 1) {
            if rows
                .iter()
                .map(|&i| &legs[i].units.number)
                .sum::<Number>()
                .is_zero()
            {
                for &i in &rows {
                    legs[i].movement = Some(rows[0]);
                }
                continue;
            }
            let mut unmatched = BTreeMap::<Number, Vec<usize>>::new();
            for i in rows {
                let n = &legs[i].units.number;
                if let Some(j) = unmatched.get_mut(&-n).and_then(Vec::pop) {
                    legs[i].movement = Some(j);
                    legs[j].movement = Some(j);
                } else {
                    unmatched.entry(n.clone()).or_default().push(i);
                }
            }
        }
        let mut charges = BTreeMap::<_, Vec<usize>>::new();
        for (i, l) in legs.iter().enumerate() {
            if l.charge() && l.execution.is_none() && l.units.number > Number::ZERO {
                charges.entry(l.units.currency.clone()).or_default().push(i);
            }
        }
        for (unit, fees) in &charges {
            let amount = fees.iter().map(|&i| &legs[i].units.number).sum::<Number>();
            let mut debits = Vec::new();
            let mut credit = Number::ZERO;
            for (i, l) in legs.iter().enumerate().filter(|(_, l)| {
                l.movement.is_none()
                    && l.category.is_none()
                    && l.basis.is_none()
                    && l.execution.is_none()
                    && &l.units.currency == unit
            }) {
                if l.units.number < Number::ZERO {
                    debits.push(i);
                } else {
                    credit += &l.units.number;
                }
            }
            if credit.is_zero()
                || debits
                    .iter()
                    .map(|&i| &legs[i].units.number)
                    .sum::<Number>()
                    + &credit
                    + amount
                    != Number::ZERO
            {
                continue;
            }
            // Debits in the receiving account are separate charges. Reserve
            // the principal from the sole sender, including a combined row.
            debits.retain(|&i| {
                !legs.iter().any(|l| {
                    l.movement.is_none()
                        && l.category.is_none()
                        && l.basis.is_none()
                        && l.execution.is_none()
                        && &l.units.currency == unit
                        && l.units.number > Number::ZERO
                        && l.posting.account == legs[i].posting.account
                })
            });
            let Some(&sender) = debits.first() else {
                continue;
            };
            if debits
                .iter()
                .any(|&i| legs[i].posting.account != legs[sender].posting.account)
                || debits
                    .iter()
                    .map(|&i| -&legs[i].units.number)
                    .sum::<Number>()
                    < credit
            {
                continue;
            }
            for l in legs.iter_mut().filter(|l| {
                l.movement.is_none()
                    && l.category.is_none()
                    && l.basis.is_none()
                    && l.execution.is_none()
                    && &l.units.currency == unit
                    && l.units.number > Number::ZERO
            }) {
                l.movement = Some(sender);
            }
            debits.sort_by_key(|&i| {
                (
                    legs[i].units.number != -&credit,
                    legs[i].units.number.clone(),
                )
            });
            for i in debits {
                if credit.is_zero() {
                    break;
                }
                let n = -&legs[i].units.number;
                if n > credit {
                    let mut rest = legs[i].clone();
                    rest.units.number += &credit;
                    legs[i].units.number = -credit;
                    legs[i].movement = Some(sender);
                    legs.push(rest);
                    break;
                }
                legs[i].movement = Some(sender);
                credit -= n;
            }
        }
        let mut groups = BTreeMap::<_, Vec<usize>>::new();
        for (i, l) in legs.iter().enumerate() {
            if l.movement.is_some() || l.category.is_some() || l.fee_payer.is_some() {
                continue;
            }
            let cost = l.posting.cost.as_ref().map(|c| {
                (
                    c.currency.clone(),
                    c.number.as_ref().and_then(|n| n.per_unit()),
                )
            });
            let rate = if cost.is_none() && !l.units.number.is_zero() {
                l.execution
                    .as_ref()
                    .map(|price| (price.currency.clone(), &price.number / &l.units.number))
            } else {
                None
            };
            groups
                .entry((l.units.currency.clone(), cost, rate))
                .or_default()
                .push(i);
        }
        for indices in groups.values().filter(|v| v.len() >= 2) {
            if indices
                .iter()
                .any(|&i| legs[i].basis.is_some() || legs[i].posting.price.is_some())
                && indices
                    .iter()
                    .all(|&i| legs[i].posting.account == legs[indices[0]].posting.account)
            {
                continue;
            }
            if indices
                .iter()
                .map(|&i| &legs[i].units.number)
                .sum::<Number>()
                .is_zero()
            {
                for &i in indices {
                    legs[i].movement = Some(indices[0]);
                }
            } else {
                // Unpriced principal and an extra same-asset fee debit.
                for &i in indices {
                    if legs[i].units.number <= Number::ZERO || legs[i].movement.is_some() {
                        continue;
                    }
                    let mut matches = indices.iter().copied().filter(|&j| {
                        legs[j].posting.account != legs[i].posting.account
                            && legs[j].units.number == -&legs[i].units.number
                            && legs[j].movement.is_none()
                    });
                    if let Some(j) = matches.next()
                        && matches.next().is_none()
                        && indices
                            .iter()
                            .filter(|&&k| legs[k].units.number == legs[i].units.number)
                            .count()
                            == 1
                    {
                        legs[i].movement = Some(i);
                        legs[j].movement = Some(i);
                    }
                }
            }
        }
    }
}

// For an unpriced disposal, reconstruct the signed proceeds from the booked
// lot basis and linked gain or loss. Allocate across split lots by quantity.
// Never assign a transaction-wide gain to one of several different trades.
fn resolve_sale(legs: &mut [Fact<'_>]) {
    let Some(sale) = legs.iter().find(|l| l.unpriced_sale()) else {
        return;
    };
    let symbol = sale.units.currency.clone();
    let mut quantity = Number::ZERO;
    let mut proceeds = Number::ZERO;
    let mut unit = None;
    let mut gain = false;
    for l in legs.iter().filter(|l| l.movement.is_none()) {
        let value = if l.unpriced_sale() && l.units.currency == symbol {
            quantity += &l.units.number;
            l.weight().clone()
        } else if l.category == Some("gain") {
            gain = true;
            l.units.clone()
        } else if l.posting.cost.is_some()
            && !(l.units.currency == symbol && l.units.number > Number::ZERO)
        {
            return;
        } else {
            continue;
        };
        if unit.as_ref().is_some_and(|c| c != &value.currency) {
            return;
        }
        unit = Some(value.currency);
        proceeds += value.number;
    }
    // A replacement lot can consume all the proceeds. General income
    // and unexplained debits cannot establish a break-even execution.
    let mut receipts = Number::ZERO;
    let mut known = true;
    for l in legs.iter().filter(|l| {
        l.movement.is_none()
            && !l.unpriced_sale()
            && unit.as_ref() == Some(&l.weight().currency)
            && !l.weight().number.is_zero()
    }) {
        if !l.charge()
            && (l.category.is_some() || (l.weight().number < Number::ZERO && l.related.is_empty()))
        {
            known = false;
        }
        receipts += &l.weight().number;
    }
    let cash_receipt = known && receipts == -&proceeds;
    if (gain || cash_receipt)
        && let Some(unit) = unit
    {
        for l in legs.iter_mut().filter(|l| l.unpriced_sale()) {
            l.execution = Some(Amount::new(
                &proceeds * &l.units.number / &quantity,
                unit.clone(),
            ));
        }
    }
}

/// Sale proceeds or purchase consideration. Never use a disposed lot's
/// historical cost or the transferred basis as a market price.
fn consideration(
    p: &rustledger_core::Posting,
    amount: &rustledger_core::Amount,
) -> Option<rustledger_core::Amount> {
    // Acquisition basis is the actual booked payment. A price can be indicative.
    if amount.number > Number::ZERO && p.cost.is_some() {
        return rustledger_booking::posting_weight(p);
    }
    if let Some(annotation) = &p.price
        && let Some(price) = annotation.amount()
    {
        return Some(rustledger_core::Amount::new(
            rustledger_booking::price_weight(
                amount.number.clone(),
                price.number.clone(),
                annotation.kind,
            ),
            price.currency.clone(),
        ));
    }
    None
}

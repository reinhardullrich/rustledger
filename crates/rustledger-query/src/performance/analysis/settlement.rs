//! Resolve trade proceeds and payment sources before portfolio selection.
use super::super::PaymentEvidence;
use super::{Allocation, Analysis, Exchange, Fact, Payment};
use rustledger_core::{Amount, Number};
use std::collections::{BTreeMap, BTreeSet};

// One transaction owns every charge and its unspent cash. A conversion
// claims its charges first. Only the residual can fund another purpose.
struct Settlement {
    remaining: BTreeMap<usize, Number>,
    charges: BTreeMap<usize, Vec<(usize, Payment)>>,
    splits: BTreeMap<usize, Number>,
}

impl Settlement {
    fn new(facts: &[Fact<'_>]) -> Self {
        Self {
            remaining: facts
                .iter()
                .enumerate()
                .filter(|(_, l)| l.charge() && l.execution.is_none() && !l.units.number.is_zero())
                .map(|(i, l)| (i, l.units.number.clone()))
                .collect(),
            charges: BTreeMap::new(),
            splits: BTreeMap::new(),
        }
    }

    fn record(&mut self, cost: usize, payer: usize, payment: Payment) -> Result<(), String> {
        let left = self
            .remaining
            .get_mut(&cost)
            .ok_or("payment already allocated")?;
        let amount = &payment.received.number;
        if amount.is_sign_negative() != left.is_sign_negative() || amount.abs() > left.abs() {
            return Err(format!(
                "overallocated charge at posting {}",
                payment.destination_posting
            ));
        }
        *left -= amount;
        if left.is_zero() {
            self.remaining.remove(&cost);
        }
        self.charges.entry(cost).or_default().push((payer, payment));
        Ok(())
    }
}

impl Payment {
    pub(super) fn new(
        source_posting: usize,
        destination_posting: usize,
        purpose: &'static str,
        evidence: PaymentEvidence,
        paid: Amount,
        received: Amount,
    ) -> Self {
        let rate = &received.number / &paid.number;
        Self {
            source_posting,
            destination_posting,
            purpose,
            evidence,
            paid,
            received,
            rate,
        }
    }
}

// Reserve itemized debits first. Split combined payments only within a
// single payer. Return fact indices separately from journal indices.
fn allocate_charges(
    facts: &[Fact<'_>],
    costs: &[usize],
    eligible: &[usize],
) -> Option<Vec<(usize, usize, Payment)>> {
    let mut left: BTreeMap<_, _> = eligible
        .iter()
        .map(|&i| (i, -&facts[i].units.number))
        .collect();
    let mut charges = costs.to_vec();
    charges.sort_by_key(|&i| {
        (
            facts[i].units.number.abs(),
            facts[i].posting.account.as_str(),
        )
    });
    let mut payments = Vec::new();
    let mut remaining = Vec::new();
    let record = |c: usize, i: usize, n: Number| {
        let amount = Amount::new(n, facts[c].units.currency.clone());
        (
            c,
            i,
            Payment::new(
                facts[i].index,
                facts[c].index,
                facts[c].category.expect("charge"),
                PaymentEvidence::Unique,
                amount.clone(),
                amount,
            ),
        )
    };
    // A single fee line can collect several fully itemized payments.
    if costs.len() == 1
        && left.values().sum::<Number>() == facts[costs[0]].units.number
        && left.values().all(|n| {
            !n.is_zero() && n.is_sign_negative() == facts[costs[0]].units.number.is_sign_negative()
        })
    {
        return Some(
            left.into_iter()
                .map(|(i, n)| record(costs[0], i, n))
                .collect(),
        );
    }
    // Prefer a whole paying account over a coincidental match on one
    // line of a split debit.
    let mut totals = BTreeMap::<_, Number>::new();
    for (&i, n) in &left {
        *totals.entry(facts[i].posting.account.as_str()).or_default() += n;
    }
    for c in charges {
        let amount = &facts[c].units.number;
        if totals.len() > 1 && totals.values().any(|n| n == amount) {
            remaining.push(c);
            continue;
        }
        let mut exact = left.iter().filter(|(_, n)| *n == amount).map(|(&i, _)| i);
        if let Some(i) = exact.next() {
            if exact.any(|j| facts[j].posting.account != facts[i].posting.account) {
                return None;
            }
            left.remove(&i);
            payments.push(record(c, i, amount.clone()));
        } else {
            remaining.push(c);
        }
    }
    if remaining.is_empty() {
        return Some(payments);
    }
    // Account totals resolve itemized payments even when a statement
    // splits a debit. Never assign equal amounts across different payers.
    let mut accounts = BTreeMap::<_, Vec<_>>::new();
    for (i, n) in left {
        accounts
            .entry(facts[i].posting.account.as_str())
            .or_default()
            .push((i, n));
    }
    for c in remaining {
        let amount = &facts[c].units.number;
        let account = if accounts.len() == 1 {
            *accounts.keys().next()?
        } else {
            let mut matching = accounts
                .iter()
                .filter(|(_, r)| r.iter().map(|(_, n)| n).sum::<Number>() == *amount);
            let name = *matching.next()?.0;
            if matching.next().is_some() {
                return None;
            }
            name
        };
        let rows = accounts.get_mut(account)?;
        let balance = rows.iter().map(|(_, n)| n).sum::<Number>();
        if balance.is_zero()
            || rows
                .iter()
                .any(|(_, n)| n.is_sign_negative() != balance.is_sign_negative())
            || (amount.is_sign_negative() == balance.is_sign_negative()
                && amount.abs() > balance.abs())
        {
            return None;
        }
        for (i, n) in rows.iter_mut() {
            let used = amount * &*n / &balance;
            let mut item = record(c, *i, used.clone());
            if *n != balance && (used != *n || *n != -&facts[*i].units.number) {
                item.2.evidence = PaymentEvidence::Proportional;
            }
            payments.push(item);
            *n -= used;
        }
        if amount == &balance {
            accounts.remove(account);
        }
    }
    Some(payments)
}

impl Analysis<'_> {
    pub(super) fn settle_payments(&mut self, cash: impl Fn(&str) -> bool) -> Result<(), String> {
        // Linked transfers already have explicit pairs. Do not infer new
        // counterparties from their amounts.
        if self.linked {
            for pair in self.facts.chunks_exact_mut(2) {
                let [source, dest] = pair else { unreachable!() };
                if dest.charge() {
                    dest.fee_payer = Some(source.index);
                }
                if !dest.units.number.is_zero() {
                    dest.payments.push(Payment::new(
                        source.index,
                        dest.index,
                        dest.category.unwrap_or("transfer"),
                        PaymentEvidence::Explicit,
                        dest.units.clone(),
                        dest.units.clone(),
                    ));
                }
            }
            return Ok(());
        }
        let mut pools = BTreeMap::<_, Vec<usize>>::new();
        for (i, l) in self.facts.iter().enumerate() {
            if l.movement.is_none()
                && l.basis.is_none()
                && l.category.is_none()
                && let Some(quote) = &l.execution
                && cash(l.units.currency.as_str())
                && cash(quote.currency.as_str())
                && !quote.number.is_zero()
            {
                pools.entry(quote.currency.clone()).or_default().push(i);
            }
        }
        let mut payments = Settlement::new(&self.facts);
        for fills in pools.into_values() {
            let exchanges = self.settle(fills, &mut payments)?;
            self.exchanges.extend(exchanges);
        }
        // Only payments that have not been claimed by an exchange remain.
        let mut by_unit = BTreeMap::<_, Vec<usize>>::new();
        for (&i, left) in &payments.remaining {
            if left != &self.facts[i].units.number {
                return Err("incomplete charge allocation".into());
            }
            by_unit
                .entry(self.facts[i].units.currency.clone())
                .or_default()
                .push(i);
        }
        let mut owned = BTreeSet::new();
        for (unit, costs) in by_unit {
            let cash: Vec<_> = self
                .facts
                .iter()
                .enumerate()
                .filter(|(_, f)| {
                    f.category.is_none()
                        && f.movement.is_none()
                        && f.basis.is_none()
                        && f.execution.is_none()
                        && f.units.currency == unit
                        && !f.units.number.is_zero()
                })
                .map(|(i, _)| i)
                .collect();
            let total = costs
                .iter()
                .map(|&i| &self.facts[i].units.number)
                .sum::<Number>();
            let debits: Vec<_> = cash
                .iter()
                .copied()
                .filter(|&i| {
                    self.facts[i].units.number.is_sign_negative() != total.is_sign_negative()
                })
                .collect();
            let trade = self.facts.iter().any(|f| {
                f.movement.is_none()
                    && (f.basis.as_ref().is_some_and(|b| b.currency == unit)
                        || (f.execution.is_some() && f.units.currency == unit))
            });
            let exact = debits
                .iter()
                .map(|&i| &self.facts[i].units.number)
                .sum::<Number>()
                == -&total;
            let separate = exact && !trade && debits.len() == cash.len();
            // Net sale proceeds or distributions can include a withheld cost.
            let payers = if debits.is_empty() { &cash } else { &debits };
            if payers.is_empty() {
                continue;
            }
            if let Some(parts) = allocate_charges(&self.facts, &costs, payers) {
                for (i, j, payment) in parts {
                    payments.record(i, j, payment)?;
                }
                if separate {
                    owned.extend(debits);
                }
            } else {
                self.unresolved_charges.push((payers.clone(), costs));
            }
        }
        for &i in &owned {
            self.facts[i].fee_payer = Some(i);
        }
        for (i, parts) in payments.charges {
            if payments.remaining.contains_key(&i) {
                return Err("incomplete charge allocation".into());
            }
            // Keep each independently owned part selectable. Journal indices
            // remain stable when one expense is paid by several accounts.
            let mut pieces = BTreeMap::<_, Vec<Payment>>::new();
            for (j, payment) in parts {
                pieces
                    .entry(owned.contains(&j).then_some(j))
                    .or_default()
                    .push(payment);
            }
            let original = self.facts[i].clone();
            for (n, (payer, items)) in pieces.into_iter().enumerate() {
                let mut part = original.clone();
                part.fee_payer = payer;
                part.units.number = items.iter().map(|p| &p.received.number).sum();
                for payment in items {
                    if payment.paid.currency != part.units.currency {
                        let value = part.charge_payment.get_or_insert_with(|| {
                            Amount::new(Number::ZERO, payment.paid.currency.clone())
                        });
                        value.number += &payment.paid.number;
                    }
                    part.related.push(payment.source_posting);
                    part.payments.push(payment);
                }
                if n == 0 {
                    self.facts[i] = part;
                } else {
                    self.facts.push(part);
                }
            }
        }
        for (i, amount) in payments.splits {
            let mut part = self.facts[i].clone();
            self.facts[i].units.number -= &amount;
            part.units.number = amount;
            self.facts.push(part);
        }
        Ok(())
    }

    // Resolve distinct itemized cash payments before pooling. A partial
    // account selection then sees the exact rate for its counterparty.
    fn match_cash_fills(
        &self,
        fills: &[usize],
        funding: &[usize],
        payments: &Settlement,
    ) -> Option<Vec<Exchange>> {
        if fills.len() < 2 || fills.len() != funding.len() {
            return None;
        }
        let mut available = BTreeMap::new();
        for &i in funding {
            let f = &self.facts[i];
            if f.basis.is_some() || f.category.is_some() || f.execution.is_some() {
                return None;
            }
            let mut principal = -&f.units.number;
            if let Some(fee) = payments.splits.get(&i) {
                principal += fee;
            }
            if available.insert(principal, i).is_some() {
                return None;
            }
        }
        fills
            .iter()
            .map(|&j| {
                let fill = &self.facts[j];
                let i = available.remove(&fill.weight().number)?;
                let payer = &self.facts[i];
                let mut paid = Amount::new(-&fill.weight().number, payer.units.currency.clone());
                let mut received = fill.units.clone();
                let mut source = payer.index;
                let mut dest = fill.index;
                if paid.number > Number::ZERO {
                    std::mem::swap(&mut paid, &mut received);
                    std::mem::swap(&mut source, &mut dest);
                }
                paid.number = -paid.number;
                let part = Allocation {
                    share: Number::ONE,
                    amount: Amount::new(-&fill.units.number, fill.units.currency.clone()),
                    sources: vec![fill.index],
                    payments: vec![Payment::new(
                        source,
                        dest,
                        "exchange",
                        PaymentEvidence::Unique,
                        paid,
                        received,
                    )],
                };
                Some(Exchange {
                    fills: vec![j],
                    funding: vec![(i, vec![part])],
                    trade: false,
                })
            })
            .collect()
    }

    // Fix the exchange amounts once in their native currencies. Projection
    // chooses the side of this exchange that crosses a portfolio boundary.
    fn settle(
        &self,
        mut fills: Vec<usize>,
        payments: &mut Settlement,
    ) -> Result<Vec<Exchange>, String> {
        let first = &self.facts[fills[0]];
        let currency = first.weight().currency.clone();
        let source = fills
            .iter()
            .map(|&i| &self.facts[i].weight().number)
            .sum::<Number>();
        let ambiguous = || format!("ambiguous exchange settlement for {currency}");
        if source.is_zero()
            || fills.iter().any(|&i| {
                self.facts[i].weight().number.is_sign_negative() != source.is_sign_negative()
            })
        {
            return Err(ambiguous());
        }
        let mut funding = Vec::new();
        let mut costs = Vec::new();
        for (i, l) in self.facts.iter().enumerate() {
            if l.movement.is_some()
                || l.weight().currency != currency
                || fills.contains(&i)
                || l.units.number.is_zero()
            {
                continue;
            }
            if l.charge() && l.execution.is_none() {
                costs.push(i);
            } else {
                funding.push(i);
            }
        }
        let trade = funding.iter().any(|&i| self.facts[i].basis.is_some());
        let fees = costs
            .iter()
            .map(|&i| &self.facts[i].units.number)
            .sum::<Number>();
        if &source
            + funding
                .iter()
                .map(|&i| &self.facts[i].weight().number)
                .sum::<Number>()
            + &fees
            != Number::ZERO
        {
            return Err(ambiguous());
        }
        // An exchange covering just the executions did not pay the charges.
        // Compare with proceeds, not the booked basis: a gain can equal a fee.
        let principal = funding
            .iter()
            .filter(|&&i| self.facts[i].basis.is_some())
            .map(|&i| {
                self.facts[i]
                    .execution
                    .as_ref()
                    .filter(|a| a.currency == currency)
                    .map(|a| &a.number)
            })
            .sum::<Option<Number>>();
        // A security trade can settle partly in its own currency. Leave
        // these units intact. Only the exchanged portion uses the fill rate.
        let cash: Vec<_> = funding
            .iter()
            .copied()
            .filter(|&i| {
                let f = &self.facts[i];
                f.basis.is_none() && f.category.is_none() && f.execution.is_none()
            })
            .collect();
        let paid = cash
            .iter()
            .map(|&i| &self.facts[i].units.number)
            .sum::<Number>();
        let retained = trade
            && !paid.is_zero()
            && paid != -&fees
            && paid.is_sign_negative() == source.is_sign_negative()
            && principal.as_ref().is_none_or(|p| {
                p.abs() > source.abs() && p + &source + &paid + &fees == Number::ZERO
            });
        // Charges paid out of the unconverted balance remain in that currency.
        let withheld = if !trade || costs.is_empty() || retained {
            Number::ZERO
        } else if let Some(principal) = principal {
            -(&source + principal)
        } else if paid == -&fees {
            Number::ZERO
        } else {
            fees.clone()
        };
        let separate = if retained {
            Number::ZERO
        } else {
            &fees - &withheld
        };
        if !withheld.is_zero() {
            let charged = if separate.is_zero() {
                costs.clone()
            } else {
                unique_charges(&self.facts, &costs, &withheld, &currency)?
            };
            let target = &first.units.currency;
            if fills
                .iter()
                .any(|&i| &self.facts[i].units.currency != target)
            {
                return Err(format!("ambiguous fee funding for {currency}"));
            }
            for i in charged {
                for &j in &fills {
                    let f = &self.facts[j];
                    let cost = &self.facts[i];
                    let paid = Amount::new(
                        &cost.units.number * &f.units.number / &source,
                        target.clone(),
                    );
                    let received = Amount::new(
                        &cost.units.number * &f.weight().number / &source,
                        currency.clone(),
                    );
                    payments.record(
                        i,
                        j,
                        Payment::new(
                            f.index,
                            cost.index,
                            cost.category.expect("charge"),
                            if fills.len() > 1 {
                                PaymentEvidence::Proportional
                            } else {
                                PaymentEvidence::Unique
                            },
                            paid,
                            received,
                        ),
                    )?;
                }
                costs.retain(|&j| j != i);
            }
        }
        if retained && !costs.is_empty() {
            let retained_cash: Vec<_> = cash
                .iter()
                .copied()
                .filter(|&i| {
                    self.facts[i].units.number.is_sign_negative() == paid.is_sign_negative()
                })
                .collect();
            let balance = retained_cash
                .iter()
                .map(|&i| &self.facts[i].units.number)
                .sum::<Number>();
            for &i in &costs {
                let cost = &self.facts[i];
                for &j in &retained_cash {
                    let amount = Amount::new(
                        &cost.units.number * &self.facts[j].units.number / &balance,
                        currency.clone(),
                    );
                    payments.record(
                        i,
                        j,
                        Payment::new(
                            self.facts[j].index,
                            cost.index,
                            cost.category.expect("charge"),
                            if retained_cash.len() > 1 {
                                PaymentEvidence::Proportional
                            } else {
                                PaymentEvidence::Unique
                            },
                            amount.clone(),
                            amount,
                        ),
                    )?;
                }
            }
        }
        let mut total = source;
        if retained {
            funding.retain(|i| !cash.contains(i));
            fills.extend_from_slice(&cash);
            // The trade also funded any commission deducted from the
            // unconverted proceeds. Its own leg stays classified as a cost.
            total += &paid + &fees;
        }
        if !separate.is_zero() {
            let paid = allocate_charges(&self.facts, &costs, &cash)
                .or_else(|| {
                    // A combined debit can be identified after the other
                    // itemized exchange principals have been reserved.
                    if trade || cash.len() != fills.len() || cash.len() < 2 {
                        return None;
                    }
                    let mut principals: BTreeSet<_> = fills
                        .iter()
                        .map(|&i| self.facts[i].weight().number.clone())
                        .collect();
                    if principals.len() != fills.len() {
                        return None;
                    }
                    let mut residual = Vec::new();
                    for &j in &cash {
                        if !principals.remove(&-&self.facts[j].units.number) {
                            residual.push(j);
                        }
                    }
                    if residual.len() != 1
                        || cash.iter().any(|&j| {
                            j != residual[0]
                                && self.facts[j].units.number
                                    == self.facts[residual[0]].units.number
                        })
                    {
                        return None;
                    }
                    allocate_charges(&self.facts, &costs, &residual)
                })
                .ok_or_else(|| format!("ambiguous fee funding for {currency}"))?;
            for (i, j, payment) in paid {
                *payments.splits.entry(j).or_default() -= &payment.paid.number;
                payments.record(i, j, payment)?;
            }
            funding.retain(|&j| {
                if payments.splits.get(&j) == Some(&self.facts[j].units.number) {
                    payments.splits.remove(&j);
                    false
                } else {
                    true
                }
            });
        }
        // Match against the remaining principal, including debits that
        // paid a separate commission. Never pool an identifiable pair.
        if let Some(matches) = self.match_cash_fills(&fills, &funding, payments) {
            return Ok(matches);
        }
        // Group the actual fills by destination currency. A single
        // counterparty can fund several currencies at different rates.
        let mut basket = BTreeMap::<_, (Number, Number, Vec<usize>)>::new();
        for &i in &fills {
            let f = &self.facts[i];
            let (weight, units, origins) = basket.entry(f.units.currency.clone()).or_default();
            *weight += &f.weight().number;
            *units += &f.units.number;
            origins.push(f.index);
        }
        if retained {
            let (weight, units, origins) = basket.get_mut(&currency).ok_or_else(ambiguous)?;
            *weight += &fees;
            *units += &fees;
            origins.extend(costs.iter().copied());
        }
        if total.is_zero() {
            return Err(ambiguous());
        }
        let evidence = if funding.len() > 1 && fills.len() > 1 {
            PaymentEvidence::Proportional
        } else {
            PaymentEvidence::Unique
        };
        let funding = funding
            .into_iter()
            .map(|i| {
                let mut original = self.facts[i].weight().number.clone();
                if let Some(fee) = payments.splits.get(&i) {
                    original -= fee;
                }
                let parts = basket
                    .iter()
                    .map(|(unit, (weight, units, origins))| Allocation {
                        share: weight / &total,
                        amount: Amount::new(&original * units / &total, unit.clone()),
                        sources: origins.clone(),
                        payments: origins
                            .iter()
                            .filter_map(|&j| {
                                let fill = &self.facts[j];
                                let part = &original * &fill.weight().number / &total;
                                if part.is_zero() {
                                    return None;
                                }
                                let from = Amount::new(part.abs(), currency.clone());
                                let to = Amount::new(
                                    (&original * &fill.units.number / &total).abs(),
                                    unit.clone(),
                                );
                                let other = self.facts[i].index;
                                Some(if part.is_sign_negative() {
                                    Payment::new(other, fill.index, "exchange", evidence, from, to)
                                } else {
                                    Payment::new(fill.index, other, "exchange", evidence, to, from)
                                })
                            })
                            .collect(),
                    })
                    .collect();
                (i, parts)
            })
            .collect();
        Ok(vec![Exchange {
            fills,
            funding,
            trade,
        }])
    }
}

// Count distinct subsets by exact subtotal. Keep one witness only for
// unique sums. This includes combinations on both sides of the split.
fn unique_charges(
    facts: &[Fact<'_>],
    costs: &[usize],
    wanted: &Number,
    currency: &str,
) -> Result<Vec<usize>, String> {
    let mut sums = BTreeMap::from([(Number::ZERO, Some(Vec::new()))]);
    let positive = costs.iter().all(|&i| facts[i].units.number > Number::ZERO);
    for &i in costs {
        let amount = &facts[i].units.number;
        for (sum, rows) in sums.clone() {
            let next = sum + amount;
            if positive && next > *wanted {
                continue;
            }
            sums.entry(next)
                .and_modify(|slot| *slot = None)
                .or_insert_with(|| {
                    rows.map(|mut v| {
                        v.push(i);
                        v
                    })
                });
        }
        // Untrusted statement input can otherwise create exponentially
        // many distinct totals. Never guess when the search is incomplete.
        if sums.len() > 16384 {
            return Err(format!(
                "too many possible charge allocations for {currency}; separate the payments"
            ));
        }
    }
    sums.remove(wanted)
        .flatten()
        .ok_or_else(|| format!("ambiguous fee funding for {currency}"))
}

// With a trade in USD, both "-100 USD @@ 80 EUR, 80 EUR" and
// "-100 USD, 80 EUR @@ 100 USD" describe the same conversion. Orient
// the quote towards the trade currency before allocating the proceeds.
pub(super) fn normalize_conversion(
    facts: &mut [Fact<'_>],
    cash: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let currencies: BTreeSet<_> = facts
        .iter()
        .filter(|l| l.movement.is_none())
        .filter_map(|l| l.basis.as_ref().map(|b| b.currency.clone()))
        .collect();
    if currencies.is_empty() {
        return Ok(());
    }
    let mut quotes = BTreeMap::<_, Vec<usize>>::new();
    for (i, f) in facts.iter().enumerate() {
        let Some(price) = &f.execution else { continue };
        if f.movement.is_none()
            && f.category.is_none()
            && f.basis.is_none()
            && currencies.contains(&f.units.currency)
            && !currencies.contains(&price.currency)
            && cash(f.units.currency.as_str())
            && cash(price.currency.as_str())
            && !price.number.is_zero()
        {
            quotes
                .entry((
                    price.currency.clone(),
                    f.units.currency.clone(),
                    price.number.is_sign_negative(),
                ))
                .or_default()
                .push(i);
        }
    }
    for ((target, unit, negative), priced) in quotes {
        let mut receipts: Vec<_> = facts
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                l.category.is_none()
                    && l.movement.is_none()
                    && l.basis.is_none()
                    && l.execution.is_none()
                    && l.units.currency == target
                    && !l.units.number.is_zero()
                    && l.units.number.is_sign_negative() != negative
            })
            .map(|(i, _)| i)
            .collect();
        if receipts.is_empty() {
            continue;
        }
        let total = -priced
            .iter()
            .map(|&i| &facts[i].weight().number)
            .sum::<Number>();
        let ambiguous = || format!("ambiguous exchange settlement for {target}");
        if receipts
            .iter()
            .map(|&i| &facts[i].units.number)
            .sum::<Number>()
            != total
        {
            receipts.retain(|&i| facts[i].units.number == total);
            if receipts.len() != 1 {
                return Err(ambiguous());
            }
        }
        let mut unmatched = Vec::new();
        // Preserve distinct execution rates where the corresponding amount is known.
        for i in priced {
            let mut matching = receipts
                .iter()
                .copied()
                .filter(|&j| facts[j].units.number == -&facts[i].weight().number);
            if let Some(j) = matching.next()
                && matching.all(|k| facts[k].posting.account == facts[j].posting.account)
            {
                facts[j].execution = Some(Amount::new(-&facts[i].units.number, unit.clone()));
                facts[j].related.push(facts[i].index);
                facts[i].execution = None;
                facts[i].related.push(facts[j].index);
                receipts.retain(|&k| k != j);
            } else {
                unmatched.push(i);
            }
        }
        if unmatched.is_empty() {
            continue;
        }
        let sum = -unmatched
            .iter()
            .map(|&i| &facts[i].weight().number)
            .sum::<Number>();
        let amount = -unmatched
            .iter()
            .map(|&i| &facts[i].units.number)
            .sum::<Number>();
        if receipts
            .iter()
            .any(|&j| facts[j].posting.account != facts[receipts[0]].posting.account)
            && unmatched
                .iter()
                .any(|&i| &facts[i].units.number * &sum != &facts[i].weight().number * &amount)
        {
            return Err(ambiguous());
        }
        for &j in &receipts {
            facts[j].execution = Some(Amount::new(
                &amount * &facts[j].units.number / &sum,
                unit.clone(),
            ));
            for &i in &unmatched {
                facts[j].related.push(facts[i].index);
                facts[i].related.push(facts[j].index);
            }
        }
        for i in unmatched {
            facts[i].execution = None;
        }
    }
    Ok(())
}

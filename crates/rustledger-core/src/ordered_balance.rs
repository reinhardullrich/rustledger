//! A running balance with Python beancount's `Inventory` semantics, summed
//! exactly: [`OrderedBalance`].
//!
//! The canonical home of the summarization balance shared by BQL's
//! `OPEN ON` / `CLOSE` (`rustledger-query`'s `summarize`, #3221) and the date
//! window's clamp (`rustledger-ops`'s `clamp`, behind `rledger report --from`
//! and the FFI component's clamp that rustfava runs for Fava's time filter).
//! Both reproduce beancount's `summarize` steps, and both used to re-derive
//! the sum with a per-step fold padded to the widest scale, which ignored
//! beancount's zero-drops.

use std::collections::BTreeMap;

use rustc_hash::FxHashMap;

use crate::{Amount, Cost, Currency, Number, Position};
/// A position's key in an [`OrderedBalance`]: beancount's
/// `(currency, cost)`.
type BalanceKey = (Currency, Option<Cost>);

/// A running balance with Python beancount's `Inventory` semantics, in exact
/// arithmetic.
///
/// Positions are keyed by `(currency, cost)` in the order they first
/// appear, a key DROPPED when its units reach zero and appended again, with
/// the new term's scale, if it comes back.
///
/// This is the balance beancount's `summarize` functions build (`open`,
/// `close`, `clamp`): per-account balances by plain inventory addition,
/// moved at cost (`convert.get_cost`) into earnings and conversions. Its
/// order is the order beancount lists a summary's postings in (on the #2406
/// conversions ledger, the USD posting before the EUR one, although EUR
/// appeared first: its balance crossed zero on the way). The drop decides
/// the SCALE too: a key's units carry Python's scale for an exact sum, the
/// widest term's, but only since the key last came back. A balance that
/// moves `1.005 USD` in and out, then `-11 USD`, holds `-11 USD`, where a
/// running sum padded to the widest scale seen gives `-11.000`.
///
/// Amounts stay exact. The scale tracked here affects only the spelling
/// of trailing zeros in summaries.
#[derive(Clone, Debug, Default)]
pub struct OrderedBalance {
    /// Each held key's position (its units number unused), its exact units
    /// and their scale, by the sequence number of the key's arrival.
    held: BTreeMap<u64, (Position, Number, u32)>,
    /// Each held key's sequence number.
    slots: FxHashMap<BalanceKey, u64>,
    next: u64,
}

impl OrderedBalance {
    /// An empty balance.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no key is held: every key that came in has gone back to zero.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    /// Add `position`'s units, as a posting adds to beancount's `Inventory`.
    pub fn add(&mut self, position: &Position) {
        let number = position.units.number.clone();
        self.add_exact(position, &number, number.scale());
    }

    fn add_exact(&mut self, position: &Position, number: &Number, scale: u32) {
        let key = (position.units.currency.clone(), position.cost.clone());
        let held = self.slots.get(&key).copied();
        if let Some(slot) = held {
            if let Some((_, units, held_scale)) = self.held.get_mut(&slot) {
                *units += number;
                *held_scale = (*held_scale).max(scale);
                if units.is_zero() {
                    self.held.remove(&slot);
                    self.slots.remove(&key);
                }
            }
        } else if !number.is_zero() {
            self.held
                .insert(self.next, (position.clone(), number.clone(), scale));
            self.slots.insert(key, self.next);
            self.next += 1;
        }
    }

    /// Add each of `other`'s positions at cost, in its order: its units times
    /// its per-unit cost, exactly, at the product's scale (beancount's
    /// `convert.get_cost`). A cost-less position adds its units.
    pub fn add_at_cost(&mut self, other: &Self) {
        for (position, units, scale) in other.held.values() {
            match &position.cost {
                None => self.add_exact(position, units, *scale),
                Some(cost) => self.add_exact(
                    &Position::simple(Amount::new(Number::ZERO, cost.currency.clone())),
                    &(units * &cost.number),
                    scale.saturating_add(cost.number.scale()),
                ),
            }
        }
    }

    /// This balance at cost, beancount's `reduce(convert.get_cost)`.
    #[must_use]
    pub fn at_cost(&self) -> Self {
        let mut at_cost = Self::default();
        at_cost.add_at_cost(self);
        at_cost
    }

    /// Exact positions in key order.
    #[must_use]
    pub fn positions(&self) -> Vec<Position> {
        self.held
            .values()
            .map(|(key, units, scale)| {
                let mut position = key.clone();
                position.units.number = crate::with_ideal_scale(units.clone(), i64::from(*scale));
                position
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{naive_date, python_inventory_str};
    use rustledger_core::dec;

    fn amount(n: Number, c: &str) -> Position {
        Position::simple(Amount::new(n, c))
    }

    /// Python's `str(Inventory)` of the balance.
    fn render(balance: &OrderedBalance) -> String {
        python_inventory_str(&balance.positions())
    }

    /// Python drops a key that reaches zero, and never adds one that starts
    /// there: a zero-amount posting leaves no trace in the balance.
    #[test]
    fn test_ordered_balance_never_holds_a_zero_position() {
        let mut balance = OrderedBalance::new();
        balance.add(&amount(dec!(0), "USD"));
        balance.add(&amount(dec!(5.00), "EUR"));
        assert_eq!(render(&balance), "(5.00 EUR)");
        balance.add(&amount(dec!(-5.00), "EUR"));
        assert_eq!(render(&balance), "()");
        assert!(balance.is_empty());
    }

    /// beancount's `Position.sortkey`: the eight ranked currencies first in
    /// their order, then any other by the LENGTH of its code, then units.
    #[test]
    fn test_ordered_balance_renders_as_beancount_sorts_an_inventory() {
        let mut balance = OrderedBalance::new();
        for (n, c) in [
            (dec!(1), "ABCD"),
            (dec!(2), "XYZ"),
            (dec!(3), "EUR"),
            (dec!(4), "CHF"),
            (dec!(5), "USD"),
        ] {
            balance.add(&amount(n, c));
        }
        assert_eq!(render(&balance), "(5 USD, 3 EUR, 4 CHF, 2 XYZ, 1 ABCD)");
    }

    /// A key that returns to zero is dropped, and comes back at the END, with
    /// the scale of the terms after it: `1.005` in and out, then `-11`, holds
    /// `-11`, listed after the `EUR` that arrived while it was gone.
    #[test]
    fn test_ordered_balance_restarts_a_dropped_keys_scale_and_order() {
        let mut balance = OrderedBalance::new();
        balance.add(&amount(dec!(1.005), "USD"));
        balance.add(&amount(dec!(-1.005), "USD"));
        balance.add(&amount(dec!(10), "EUR"));
        balance.add(&amount(dec!(-11), "USD"));
        let numbers: Vec<String> = balance
            .positions()
            .iter()
            .map(|p| p.units.to_string())
            .collect();
        assert_eq!(numbers, ["10 EUR", "-11 USD"]);
        // While held, the widest term's scale, as Python adds.
        balance.add(&amount(dec!(0.50), "USD"));
        assert_eq!(balance.positions()[1].units.number.to_string(), "-10.50");
    }

    /// Units times cost keep their product scale when summed.
    #[test]
    fn test_ordered_balance_at_cost_is_exact() {
        let date = naive_date(2024, 1, 1).unwrap();
        let lot = |units: Number, per_unit: Number| {
            Position::with_cost(
                Amount::new(units, "XYZ"),
                Cost::new(per_unit, "USD").with_date(date),
            )
        };
        let mut balance = OrderedBalance::new();
        balance.add(&lot(dec!(3), dec!(1.10)));
        balance.add(&amount(dec!(-3.3), "USD"));
        assert_eq!(render(&balance.at_cost()), "()", "3 x 1.10 - 3.3 is zero");

        // Each term fits a `Decimal`; their sum needs 30 digits.
        let mut balance = OrderedBalance::new();
        balance.add(&amount(dec!(300.10333333333333333333333333), "USD"));
        balance.add(&amount(dec!(12.863333333333333333333333333), "USD"));
        balance.add(&amount(dec!(-312.96666666666666666666666666), "USD"));
        assert_eq!(
            balance.positions()[0].units.number.to_string(),
            "0.000000000000000000000000003"
        );
    }

    #[test]
    fn test_ordered_balance_promotes_before_cancellation() {
        let mut balance = OrderedBalance::new();
        balance.add(&amount(Number::MAX, "USD"));
        balance.add(&amount(Number::MAX, "USD"));
        assert_eq!(balance.positions()[0].units.number, Number::MAX * 2);
        balance.add(&amount(-Number::MAX, "USD"));
        balance.add(&amount(dec!(-1), "USD"));
        assert_eq!(
            balance.positions()[0].units.number,
            Number::MAX - Number::ONE
        );
    }

    /// A balance holding anything is not empty, at cost too.
    #[test]
    fn test_ordered_balance_is_empty_only_when_nothing_is_held() {
        let mut balance = OrderedBalance::new();
        assert!(balance.is_empty());
        balance.add(&amount(dec!(1), "USD"));
        assert!(!balance.is_empty());
        assert!(!balance.at_cost().is_empty());
    }

    /// `at_cost` moves each lot as its units times its per-unit cost, in the
    /// cost currency, and a cost-less position as its units.
    #[test]
    fn test_ordered_balance_at_cost_moves_each_lot_at_its_cost() {
        let date = naive_date(2024, 1, 1).unwrap();
        let mut balance = OrderedBalance::new();
        balance.add(&Position::with_cost(
            Amount::new(dec!(3), "XYZ"),
            Cost::new(dec!(1.10), "USD").with_date(date),
        ));
        balance.add(&amount(dec!(2.5), "EUR"));
        assert_eq!(render(&balance.at_cost()), "(3.30 USD, 2.5 EUR)");
    }

    #[test]
    fn test_ordered_balance_at_cost_multiplies_past_a_decimal_exactly() {
        let date = naive_date(2024, 1, 1).unwrap();
        let lot = |units: Number, per_unit: Number| {
            Position::with_cost(
                Amount::new(units, "XYZ"),
                Cost::new(per_unit, "USD").with_date(date),
            )
        };

        // `0.5 x 0.1234…79` needs 29 places.
        let mut balance = OrderedBalance::new();
        balance.add(&lot(dec!(0.5), dec!(0.1234567890123456789012345679)));
        let expected: Number = "0.06172839450617283945061728395".parse().unwrap();
        assert_eq!(balance.at_cost().positions()[0].units.number, expected);

        // Units of `2 x Number::MAX` (held exactly, past the range) at half
        // a unit each cost exactly `Number::MAX`.
        let mut balance = OrderedBalance::new();
        balance.add(&lot(Number::MAX, dec!(0.5)));
        balance.add(&lot(Number::MAX, dec!(0.5)));
        assert_eq!(balance.positions()[0].units.number, Number::MAX * 2);
        let at_cost = balance.at_cost().positions();
        assert_eq!(at_cost[0].units.number, Number::MAX);
        assert_eq!(at_cost[0].units.currency.as_str(), "USD");
    }

    /// Keep all fractional places of units times cost, including trailing zeros.
    #[test]
    fn test_ordered_balance_at_cost_preserves_significant_places_beyond_28() {
        let date = naive_date(2018, 1, 1).unwrap();
        let lot = |units: Number, per_unit: Number| {
            Position::with_cost(
                Amount::new(units, "N"),
                Cost::new(per_unit, "GBP").with_date(date),
            )
        };
        // 17 + 13 places: keep trailing zeros even when the value fits compactly.
        let mut balance = OrderedBalance::new();
        balance.add(&lot(dec!(0.10000000000000000), dec!(0.1000000000000)));
        let number = balance.at_cost().positions()[0].units.number.clone();
        assert_eq!(number.scale(), 30);
        assert_eq!(number.to_string(), "0.010000000000000000000000000000");

        // 4 + 27 places, with a nonzero residual.
        let mut balance = OrderedBalance::new();
        balance.add(&lot(dec!(11.7230), dec!(2.184594387102277573999829395)));
        balance.add(&amount(dec!(-25.61), "GBP"));
        let number = balance.at_cost().positions()[0].units.number.clone();
        assert_eq!(number.scale(), 31);
        assert_eq!(number.to_string(), "-0.0000000000000000000000000024150");
    }

    /// A zero term keeps its scale, as Python's addition does: `5 USD` and
    /// then `0.00 USD` hold `5.00 USD`, though `Number`'s own sum drops the
    /// zero's two places.
    #[test]
    fn test_ordered_balance_keeps_a_zero_terms_scale() {
        let mut balance = OrderedBalance::new();
        balance.add(&amount(dec!(5), "USD"));
        balance.add(&amount(dec!(0.00), "USD"));
        assert_eq!(render(&balance), "(5.00 USD)");
    }

    /// A lot's cost carries the product's scale, the units' places plus the
    /// cost's, even when it is zero: `3 XYZ {0.00 USD}` moved onto `5 USD`
    /// holds `5.00 USD`, as beancount's `get_cost` sum does.
    #[test]
    fn test_ordered_balance_at_cost_keeps_a_zero_products_scale() {
        let mut balance = OrderedBalance::new();
        balance.add(&amount(dec!(5), "USD"));
        balance.add(&Position::with_cost(
            Amount::new(dec!(3), "XYZ"),
            Cost::new(dec!(0.00), "USD").with_date(naive_date(2024, 1, 1).unwrap()),
        ));
        assert_eq!(render(&balance.at_cost()), "(5.00 USD)");
    }
}

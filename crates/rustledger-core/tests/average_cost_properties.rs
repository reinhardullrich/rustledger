//! Compare AVERAGE, merged balances and `{*}` with an exact weighted sum.
//! Vary scale, magnitude and side. Equal costs can coalesce before reduction.

use proptest::prelude::*;
use rustledger_core::{Amount, BookingMethod, Cost, Inventory, Number, Position};
use std::str::FromStr;

fn positive_decimal() -> impl Strategy<Value = Number> {
    (1u32..=96, any::<u128>(), 0u32..=28).prop_filter_map("fits a Number", |(bits, raw, scale)| {
        let m = i128::try_from(raw >> (128 - bits)).ok()?.max(1);
        Number::try_from_i128_with_scale(m, scale).ok()
    })
}

/// The #2363 pool, against a value computed OUTSIDE this codebase.
///
/// The property test's reference now divides by an exactly-summed denominator,
/// which is the same thing the escalation path does — so for an escalated pool
/// the two agree by construction and the property alone cannot catch a shared
/// mistake. This pins one pool to a number derived from exact rational
/// arithmetic in a separate tool:
///
/// ```text
/// units  = 1 + 0.0000000000007650000000001 + 6888859176335.69 + 79228162514263.4
/// exact total    = 86117021690600.0900000000007650000000001
/// exact quotient = 2983.482410536740787609404852...
/// rounded once   = 2983.4824105367407876094048518
/// ```
///
/// Before #2363 the function answered `...516`, dividing an exact numerator by
/// the caller's already-rounded total, and the property test called `...520`
/// correct while dividing by a total it had rounded differently again.
#[test]
fn the_2363_pool_matches_an_independently_computed_average() {
    let lots: [(&str, &str); 4] = [
        ("1", "0.00000000000000000000000002"),
        ("0.0000000000007650000000001", "1"),
        ("6888859176335.69", "37296.25078478979354335109"),
        ("79228162514263.4", "0.000000000000000000000000020"),
    ];
    let mut inv = Inventory::new();
    let mut total = Number::ZERO;
    for (u, c) in lots {
        let units = Number::from_str(u).expect("units parse");
        let cost = Number::from_str(c).expect("cost parse");
        inv.add(Position::with_cost(
            Amount::new(units.clone(), "TKN"),
            Cost::new(cost, "ETH"),
        ));
        total += units;
    }

    let r = inv
        .reduce(&Amount::new(-total, "TKN"), None, BookingMethod::Average)
        .expect("reduce");
    let got = r
        .matched
        .first()
        .and_then(|m| m.cost.as_ref())
        .map(|c| c.number.clone())
        .expect("a pooled cost");

    assert_eq!(
        got.to_string(),
        "(64232154865429087227051448983254732663096347 / 21529255422650022500000000191250000000025)",
        "the pooled average must match the independently computed value"
    );
}

/// Builds the #2363 pool and returns it with its `Number` running total.
fn pool_2363() -> (Inventory, Number) {
    let lots: [(&str, &str); 4] = [
        ("1", "0.00000000000000000000000002"),
        ("0.0000000000007650000000001", "1"),
        ("6888859176335.69", "37296.25078478979354335109"),
        ("79228162514263.4", "0.000000000000000000000000020"),
    ];
    let mut inv = Inventory::new();
    let mut total = Number::ZERO;
    for (u, c) in lots {
        let units = Number::from_str(u).expect("units parse");
        let cost = Number::from_str(c).expect("cost parse");
        inv.add(Position::with_cost(
            Amount::new(units.clone(), "TKN"),
            Cost::new(cost, "ETH"),
        ));
        total += units;
    }
    (inv, total)
}

/// `merge_average` reaches the same average through its own caller, which
/// builds its own pool total. A sabotage check found this path uncovered:
/// telling `weighted_average_cost` the total was always exact, from this caller
/// alone, left every test green.
#[test]
fn merge_average_on_the_2363_pool_matches_the_independent_value() {
    let (mut inv, _) = pool_2363();
    inv.merge_average();
    let costs: Vec<String> = inv
        .positions()
        .filter_map(|p| p.cost.as_ref())
        .map(|c| c.number.to_string())
        .collect();
    assert_eq!(costs, vec!["(64232154865429087227051448983254732663096347 / 21529255422650022500000000191250000000025)".to_string()]);
}

/// The `{*}` merge path (`plan_merge`, via `merged_pool_cost`) the same way.
/// It computed its total with `Number`'s panicking `Sum` until this change,
/// and it was uncovered in the same way as `merge_average`.
#[test]
fn a_star_merge_on_the_2363_pool_matches_the_independent_value() {
    let (inv, total) = pool_2363();
    let pool = inv
        .merged_pool_cost(&Amount::new(-total, "TKN"))
        .expect("plan")
        .expect("a costed pool");
    assert_eq!(
        pool.number.to_string(),
        "(64232154865429087227051448983254732663096347 / 21529255422650022500000000191250000000025)"
    );
}

proptest! {
    #![proptest_config(rustledger_proptest::config!(20_000))]

    #[test]
    fn average_cost_is_exact(
        lots in prop::collection::vec((positive_decimal(), positive_decimal()), 2..=5),
        short in any::<bool>(),
    ) {
        let lots: Vec<(Number, Number)> = lots
            .into_iter()
            .map(|(u, c)| (if short { -u } else { u }, c))
            .collect();

        let mut inv = Inventory::new();
        let mut total = Number::ZERO;
        for (units, cost) in &lots {
            inv.add(Position::with_cost(Amount::new(units.clone(), "TKN"), Cost::new(cost.clone(), "ETH")));
            total += units;
        }
        prop_assume!(!total.is_zero());

        // Read the lots back: `add` MERGES positions whose costs are equal in
        // value and differ only in scale, so the function sees summed units
        // where the draw had two lots.
        let pooled: Vec<(Number, Number)> = inv
            .positions()
            .filter_map(|p| p.cost.as_ref().map(|c| (p.units.number.clone(), c.number.clone())))
            .collect();

        // The other two entry points see the SAME pool, so snapshot it before
        // `reduce` changes it.
        let for_merge = inv.clone();
        let for_plan = inv.clone();

        let sale = Amount::new(-total, "TKN");
        let r = inv.reduce(&sale, None, BookingMethod::Average).expect("valid pool");
        let got = &r.matched[0].cost.as_ref().expect("costed lot").number;
        let exact_total: Number = pooled.iter().map(|(u,_)| u.clone()).sum();
        let want = pooled.iter().map(|(u,c)| u*c).sum::<Number>() / exact_total;
        prop_assert_eq!(got, &want);

        let mut merged = for_merge;
        merged.merge_average();
        prop_assert_eq!(merged.len(), 1);
        let only = merged.positions().next().unwrap();
        prop_assert_eq!(&only.cost.as_ref().unwrap().number, &want);

        let pool = for_plan.merged_pool_cost(&sale).expect("valid pool").expect("cost");
        prop_assert_eq!(pool.number, want);
    }
}

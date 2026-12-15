//! Inventory and cash legs must both survive a promotion past the compact range.
use rustledger_booking::BookingEngine;
use rustledger_core::{Amount, BookingMethod, CostNumber, CostSpec, Number, Posting, Transaction};

/// A cost-bearing buy. The cost spec carries no explicit date, so the lot's
/// acquisition date is the transaction's — which is what decides whether two
/// buys MERGE into one lot or stay separate.
fn buy(day: u32, units: Number, per_unit: Number) -> Transaction {
    let cost = CostSpec::empty()
        .with_number(CostNumber::PerUnit {
            value: per_unit.clone(),
        })
        .with_currency("USD");
    Transaction::new(
        rustledger_core::naive_date(2024, 1, day).expect("valid date"),
        "ceiling lot",
    )
    .with_synthesized_posting(
        Posting::new("Assets:Stock", Amount::new(units.clone(), "CORP")).with_cost(cost),
    )
    .with_synthesized_posting(Posting::new(
        "Assets:Cash",
        Amount::new(-(units * per_unit), "USD"),
    ))
}

#[test]
fn a_wide_merge_keeps_the_offsetting_lot() {
    let mut engine = BookingEngine::with_method(BookingMethod::None);

    engine
        .apply(&buy(1, Number::MAX, Number::new(1, 2)))
        .expect("a single MAX lot fits");
    engine
        .apply(&buy(2, -Number::MAX, Number::new(2, 2)))
        .expect("a second, opposite lot fits - the net is now zero");

    let before = engine
        .inventory(&"Assets:Stock".into())
        .cloned()
        .expect("the account holds two lots");
    engine
        .apply(&buy(1, Number::ONE, Number::new(1, 2)))
        .unwrap();
    let after = engine
        .inventory(&"Assets:Stock".into())
        .cloned()
        .expect("the account still exists");
    assert_eq!(before.units("CORP"), Number::ZERO);
    assert_eq!(after.units("CORP"), Number::ONE);
    assert!(after.positions().any(|p| p.units.number == Number::MAX + 1));
    assert!(after.positions().any(|p| p.units.number == -Number::MAX));
}

#[test]
fn a_tiny_costed_merge_updates_both_accounts() {
    let mut engine = BookingEngine::new();
    engine
        .apply(&buy(1, Number::new(1000, 0), Number::ONE))
        .unwrap();
    let mut tiny = buy(1, Number::new(1, 28), Number::ONE);
    tiny.postings.reverse();
    tiny.postings[1].booking = rustledger_core::BookingDecision::Augment;
    engine.apply(&tiny).unwrap();
    let cash = engine.inventory_snapshot(&"Assets:Cash".into()).unwrap();
    assert_eq!(
        cash.units("USD"),
        -Number::new(1000, 0) - Number::new(1, 28)
    );
    let stock = engine.inventory_snapshot(&"Assets:Stock".into()).unwrap();
    assert_eq!(stock.units("CORP"), -cash.units("USD"));
}

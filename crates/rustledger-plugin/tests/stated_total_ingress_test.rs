//! Plugin ingress requires exact weights for every stated total.

use rustledger_core::dec;
use rustledger_core::{
    Amount, BookedCost, CostNumber, CostSpec, Directive, Posting, PriceAnnotation, Transaction,
    naive_date,
};
use rustledger_plugin::native::{ImplicitPricesPlugin, NativePlugin};
use rustledger_plugin::types::{PluginInput, PluginOptions};
use rustledger_plugin::{directive_to_wrapper, wrapper_to_directive, wrapper_to_directive_with};

/// `-1 HOOL {{100.04 USD, 2015-10-01}} @ 110.00 USD`, as booking under the
/// option leaves it, against 110.00 USD of cash.
fn stated_sale() -> Directive {
    let lot_cost = dec!(125.05).checked_div(dec!(1.25)).expect("representable");
    let booked = BookedCost::try_new(lot_cost, dec!(100.04), dec!(-1)).expect("stated");
    let mut sale = Posting::new("Assets:Account1", Amount::new(dec!(-1), "HOOL"))
        .with_price(PriceAnnotation::unit(Amount::new(dec!(110.00), "USD")));
    sale.cost = Some(Box::new(CostSpec {
        origin: None,
        number: Some(CostNumber::PerUnitFromTotal(booked)),
        currency: Some("USD".into()),
        date: naive_date(2015, 10, 1),
        label: None,
        merge: false,
    }));
    Directive::Transaction(
        Transaction::new(naive_date(2015, 10, 2).unwrap(), "Sell one share")
            .with_synthesized_posting(sale)
            .with_synthesized_posting(Posting::new(
                "Assets:Other",
                Amount::new(dec!(110.00), "USD"),
            )),
    )
}

#[test]
fn plugin_ingress_requires_an_exact_product() {
    let wrapper = directive_to_wrapper(&stated_sale());
    assert!(wrapper_to_directive(&wrapper).is_ok());
    assert!(wrapper_to_directive_with(&wrapper, false).is_ok());
    let wrong = dec!(123.45) / dec!(1.234);
    assert!(BookedCost::try_new(wrong, dec!(100.04), dec!(-1)).is_err());
    let Directive::Transaction(back) =
        wrapper_to_directive_with(&wrapper, true).expect("on: the stated total round-trips")
    else {
        panic!("a transaction");
    };
    let number = back.postings[0]
        .cost
        .as_deref()
        .and_then(|c| c.number.clone());
    assert_eq!(number.clone().and_then(|n| n.total()), Some(dec!(100.04)));
    assert_eq!(number.and_then(|n| n.per_unit()), Some(dec!(100.04)));
}

#[test]
fn implicit_prices_accepts_an_exact_total_with_either_setting() {
    let run = |on: bool| {
        ImplicitPricesPlugin.process(PluginInput {
            directives: vec![directive_to_wrapper(&stated_sale())],
            options: PluginOptions {
                use_total_cost_lot_matching: on,
                ..PluginOptions::default()
            },
            config: None,
        })
    };
    let off = run(false);
    assert!(off.errors.is_empty(), "{:?}", off.errors);
    let on = run(true);
    assert!(on.errors.is_empty(), "{:?}", on.errors);
}

/// The flag is host-side only: it never reaches the wire, so the options a
/// WASM guest decodes are byte-for-byte what they were (no ABI bump), and a
/// guest reads `false`.
#[test]
fn test_plugin_options_flag_does_not_cross_the_wire() {
    let off = PluginOptions::default();
    let on = PluginOptions {
        use_total_cost_lot_matching: true,
        ..PluginOptions::default()
    };
    let bytes = rmp_serde::to_vec(&on).unwrap();
    assert_eq!(bytes, rmp_serde::to_vec(&off).unwrap());
    let decoded: PluginOptions = rmp_serde::from_slice(&bytes).unwrap();
    assert!(!decoded.use_total_cost_lot_matching);
}

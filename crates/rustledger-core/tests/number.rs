//! Representation changes, rational reference arithmetic and lossless text.
use rustledger_core::Number;
use std::collections::{BTreeSet, HashSet};

fn n(s: &str) -> Number {
    s.parse().expect("valid fixture")
}

#[test]
fn promotion_reduction_and_round_trips() {
    let mut x = Number::from(100);
    x /= 3;
    assert_eq!(x.to_string(), "(100 / 3)");
    let tiny = n("0.000000000000000001") * n("0.00000000001");
    assert_eq!(tiny.to_string(), "0.00000000000000000000000000001");
    assert_eq!((&x + &tiny) - tiny.clone(), x);
    assert_eq!((&tiny + &x) - x.clone(), tiny);
    assert_eq!((&x + &n("0.25")).to_string(), "(403 / 12)");
    let huge = n("10000000000000000000000000000");
    assert_eq!((&huge + &n("0.01")) - huge, n("0.01"));
    for value in [
        x.clone(),
        -x.clone(),
        tiny.clone(),
        n("123456789012345678901234567891.111"),
        n("1.23400"),
    ] {
        assert_eq!(n(&value.to_string()), value);
        let text = serde_json::to_string(&value).unwrap();
        assert_eq!(serde_json::from_str::<Number>(&text).unwrap(), value);
    }
    x *= 3;
    assert_eq!(x, Number::from(100));
    assert!(x.checked_div(&Number::ZERO).is_none());
    for bad in ["(1 / 0)", "0.1.2", "NaN", "1e9999999999", "(2/3/4)", ""] {
        assert!(bad.parse::<Number>().is_err(), "{bad}");
    }
}
#[test]
fn canonical_equality_and_order() {
    for values in [
        ["0.50", "(1 / 2)", "(5 / 10)"],
        ["(1 / 3)", "(2 / 6)", "(-3 / -9)"],
    ] {
        assert_eq!(values.map(n).into_iter().collect::<HashSet<_>>().len(), 1);
        assert_eq!(values.map(n).into_iter().collect::<BTreeSet<_>>().len(), 1);
    }
    assert!(n("(1 / 3)") > n("0.333333333333333333333333333333333333"));
    assert_eq!(n("1") / n("8"), n("0.125"));
}

#[test]
fn format_only_at_the_requested_boundary() {
    let third = n("(1 / 3)");
    assert_eq!(
        rustledger_core::dec!(0.00000000000000000000000000001),
        Number::new(1, 29)
    );
    let a = rustledger_core::Amount::new(third.clone(), "EUR");
    assert_eq!(a.to_string().parse::<rustledger_core::Amount>().unwrap(), a);
    assert_eq!(format!("{third:.4}"), "0.3333");
    assert_eq!(
        format!("{:.2}", n("1000000000000000000000000000000.125")),
        "1000000000000000000000000000000.12"
    );
    assert_eq!(third * 3, Number::ONE);
}

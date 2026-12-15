//! Exact proration must satisfy cross multiplication at every magnitude.
use proptest::prelude::*;
use rustledger_booking::prorate;
use rustledger_core::Number;
/// Any `Decimal`: the mantissa's width is drawn first, so small and huge
/// magnitudes are equally likely instead of almost everything being ~2^96.
fn decimal() -> impl Strategy<Value = Number> {
    (1u32..=96, any::<u128>(), any::<bool>(), 0u32..=28).prop_filter_map(
        "fits a Number",
        |(bits, raw, negative, scale)| {
            let m = i128::try_from(raw >> (128 - bits)).ok()?;
            Number::try_from_i128_with_scale(if negative { -m } else { m }, scale).ok()
        },
    )
}

proptest! {
    #![proptest_config(rustledger_proptest::config!(20_000))]

    #[test]
    fn prorate_satisfies_exact_cross_multiplication(v in decimal(), n in decimal(), d in decimal()) {
        let got = prorate(v.clone(), n.clone(), d.clone());
        if d.is_zero() {prop_assert!(got.is_none());}
        else {prop_assert_eq!(got.unwrap().clone()*d.clone(), v.clone()*n.clone());}
    }
}

//! Proration preserves exact shares, including repeating fractions.

use rustledger_booking::prorate;
use rustledger_core::Number;

fn dec(s: &str) -> Number {
    Number::from_str_exact(s).expect("literal parses")
}

#[test]
fn multiplies_first_so_a_whole_share_stays_exact() {
    // Three thirds must reconstruct the whole amount exactly.
    assert_eq!(
        prorate(Number::ONE, Number::from(3), Number::from(3)),
        Some(Number::ONE)
    );
    assert_eq!(
        prorate(Number::from(10), Number::from(3), Number::from(4)),
        Some(dec("7.5"))
    );
}

#[test]
fn computes_a_share_with_a_wide_intermediate_product() {
    let value = dec("500000000000000"); // 5e14
    let units = dec("1000000000000000"); // 1e15
    assert!((&value * &units).coefficient().is_none());

    let share = prorate(value.clone(), units.clone(), units).expect("a representable share");
    assert_eq!(share, value);
    assert_eq!(share.to_string(), "500000000000000");
}

#[test]
fn cancellation_is_exact_in_either_operand_order() {
    assert_eq!(
        prorate(Number::from(2), Number::MAX, Number::MAX),
        Some(Number::from(2)),
        "the value cancels"
    );
    assert_eq!(
        prorate(Number::MAX, Number::from(2), Number::MAX),
        Some(Number::from(2)),
        "the numerator cancels"
    );
}

#[test]
fn only_zero_denominators_are_undefined() {
    assert_eq!(
        prorate(Number::ONE, Number::ONE, Number::ZERO),
        None,
        "a zero denominator has no share to report"
    );
    assert_eq!(
        prorate(Number::MAX, Number::MAX, Number::ONE),
        Some(Number::MAX * Number::MAX)
    );
}

/// EXACT shares take Python's ideal-exponent scale, `value.scale() +
/// num.scale() - den.scale()`, on the fast path (#2349).
///
/// Every expected string here was produced by Python's `decimal`, not written
/// by hand. The first two are the cases `rust_decimal` got wrong on its own —
/// its division keeps a non-minimal scale for an exact quotient — and the last
/// two are cases where it already agreed, pinned so that a fix for the first
/// pair cannot strip scale the user actually wrote.
#[test]
fn shares_take_pythons_ideal_exponent_scale() {
    for (v, n, d, python) in [
        ("900", "1", "1000", "0.9"),    // rust_decimal alone: 0.90
        ("10", "3", "4", "7.5"),        // rust_decimal alone: 7.50
        ("100.00", "1", "1", "100.00"), // ideal scale 2 is KEPT, not normalized away
        ("1.50", "2", "3", "1.00"),
    ] {
        let share = prorate(dec(v), dec(n), dec(d)).expect("representable");
        assert_eq!(share.to_string(), python, "{v} * {n} / {d}");
    }
}

/// The Python display fixtures also apply to wide products. Check that
/// multiplying the resulting share by its denominator restores the full product.
#[test]
fn the_exact_slow_path_takes_the_same_scale() {
    for (v, n, d, python) in [
        // Product 5e29 requires a wide intermediate.
        (
            "500000000000000.00",
            "1000000000000000",
            "1000000000000000",
            "500000000000000.00",
        ),
        (
            "500000000000000",
            "1000000000000000",
            "1000000000000000",
            "500000000000000",
        ),
        // The product is exact even when the input scales add up to 36.
        (
            "0.500000000000000000",
            "1.000000000000000000",
            "2.000000000000000000",
            "0.250000000000000000",
        ),
    ] {
        let share = prorate(dec(v), dec(n), dec(d)).expect("representable");
        assert_eq!(&share * dec(d), dec(v) * dec(n));
        assert_eq!(share.to_string(), python, "{v} * {n} / {d}");
    }
}

#[test]
fn recurring_shares_keep_exact_fractions() {
    for (v, n, d, rledger, python) in [
        (
            "100",
            "1",
            "3",
            "(100 / 3)",
            "33.33333333333333333333333333",
        ),
        (
            "900",
            "1",
            "7",
            "(900 / 7)",
            "128.5714285714285714285714286",
        ),
        (
            "10.00",
            "1",
            "3",
            "(10 / 3)",
            "3.333333333333333333333333333",
        ),
    ] {
        let share = prorate(dec(v), dec(n), dec(d)).expect("representable");
        assert_eq!(share.to_string(), rledger, "{v} * {n} / {d}");
        assert_ne!(
            share.to_string(),
            python,
            "this pins the deviation, not agreement"
        );
    }
}

/// A NEGATIVE ideal scale — a divisor finer than the dividend — is where Python
/// switches to exponent form and `rust_decimal`, which has no negative scale,
/// cannot follow. Pinned as a deliberate deviation.
///
/// This is not exotic: a whole-number `@@` total split across lots of `1` and
/// `0.5` units divides by `1.5`. Python's `decimal` measured `6.0E+2` and
/// `1.80E+3` for these; the values match, the representation cannot.
#[test]
fn a_negative_ideal_scale_is_written_out_not_in_exponent_form() {
    for (v, n, d, rledger, python) in [
        ("900", "1", "1.5", "600", "6.0E+2"),
        ("900", "1", "0.5", "1800", "1.80E+3"),
    ] {
        let share = prorate(dec(v), dec(n), dec(d)).expect("representable");
        assert_eq!(share.to_string(), rledger, "{v} * {n} / {d}");
        assert_ne!(
            share.to_string(),
            python,
            "this pins the deviation, not agreement"
        );
    }
}

/// Includes a token with 18 fractional places.
#[test]
fn tiny_products_preserve_nonzero_shares() {
    for (v, n, d, python) in [
        (
            "0.0000000000000001",
            "0.0000000000001",
            "0.0000000001",
            "0.0000000000000000001",
        ),
        (
            "0.000000000000000001",
            "0.00000000001",
            "0.00000000001",
            "0.000000000000000001",
        ),
        (
            "0.00000000000000015",
            "0.0000000000001",
            "0.0000000001",
            "0.00000000000000000015",
        ),
    ] {
        assert!(!(dec(v) * dec(n)).is_zero());
        let share = prorate(dec(v), dec(n), dec(d)).expect("representable");
        assert_eq!(share, dec(python), "{v} * {n} / {d}");
        assert!(!share.is_zero());
    }
}

#[test]
fn wide_share_keeps_every_digit() {
    let (v, n, d) = (dec("1.000000000000000001"), dec("1.00000000001"), dec("4"));
    assert!((&v * &n).coefficient().is_none());
    let share = prorate(v, n, d).expect("representable");
    assert_eq!(share, dec("0.2500000000025000002500000000025"));
}

#[test]
fn prorated_share_keeps_all_written_places_on_reload() {
    let share = prorate(
        dec("0.623456789012345678"),
        dec("1.250000000000000000"),
        dec("2.5"),
    )
    .expect("representable");
    assert_eq!(share, dec("0.311728394506172839"), "value is exact");
    // 18 + 18 - 1 fractional places, including 17 trailing zeros.
    let text = format!("0.311728394506172839{}", "0".repeat(17));
    assert_eq!(share.scale(), 35);
    assert_eq!(share.to_string(), text);
    let rebuilt = dec(&text);
    assert_eq!(rebuilt, share);
    assert_eq!(rebuilt.scale(), 35);
    assert_eq!(
        rebuilt * dec("2.5"),
        dec("0.623456789012345678") * dec("1.25")
    );
}

/// A share of 5e-29 used to round to zero at the compact scale limit.
#[test]
fn test_prorate_half_floor_tie_is_not_rounded_to_zero() {
    let value = dec("0.0000000000000000000000001");
    let num = dec("0.002");
    let den = dec("4");
    assert_eq!(
        prorate(value.clone(), num.clone(), den.clone()),
        Some(Number::new(5, 29))
    );
    assert_eq!(
        prorate(value, num, -den),
        Some(Number::new(-5, 29)),
        "the sign is kept on the exact share"
    );
}

/// A product with 29 fractional places yields a share with 28.
#[test]
fn test_prorate_product_below_the_floor_share_above_it() {
    assert_eq!(
        prorate(
            dec("0.00000000000000000001"),
            dec("0.000000001"),
            dec("0.1")
        ),
        Some(dec("0.0000000000000000000000000001"))
    );
}

/// Distinguish a tiny positive share from zero.
#[test]
fn test_prorate_preserves_subfloor_values() {
    assert_eq!(
        prorate(dec("0.0000000000000000000000000001"), Number::ONE, dec("4")),
        Some(Number::new(25, 30))
    );
    assert_eq!(
        prorate(Number::ZERO, Number::ONE, dec("4")),
        Some(Number::ZERO)
    );
}

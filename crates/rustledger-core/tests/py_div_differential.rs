//! Replay the original Python operand corpus. Verify every result against
//! the rational identity, including rows the bounded reference had rounded.
use std::collections::BTreeMap;
use std::io::Read;
use std::str::FromStr;

use rustledger_core::CostNumber;
use rustledger_core::Number;

fn fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/py_div/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    let file = std::fs::File::open(path).expect("fixture exists");
    let mut text = String::new();
    flate2::read::GzDecoder::new(file)
        .read_to_string(&mut text)
        .expect("fixture is gzip text");
    text
}

#[test]
fn exact_division_on_every_fixture_row() {
    let text = fixture("cases.txt.gz");
    let mut per_tag: BTreeMap<&str, usize> = BTreeMap::new();
    for line in text.lines() {
        let mut fields = line.split(' ');
        let (Some(a), Some(b), Some(_reference), Some(tag), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            panic!("malformed fixture row: {line:?}");
        };
        // `from_str_exact`: an operand that does not parse exactly would test
        // a different division than Python ran.
        let da = Number::from_str_exact(a).unwrap_or_else(|e| panic!("{a}: {e}"));
        let db = Number::from_str_exact(b).unwrap_or_else(|e| panic!("{b}: {e}"));
        assert_eq!(da.to_string(), a, "operand renders as written");
        assert_eq!(db.to_string(), b, "operand renders as written");
        let got = da.checked_div(&db);
        if db.is_zero() {
            assert!(got.is_none());
        } else {
            assert_eq!(got.unwrap().clone() * db.clone(), da.clone(), "{line}");
        }
        *per_tag.entry(tag).or_default() += 1;
    }
    let total: usize = per_tag.values().sum();
    // A fixture that silently shrank would pass vacuously.
    assert!(total >= 100_000, "only {total} rows: {per_tag:?}");
    assert!(
        per_tag.get("exact-repr").copied().unwrap_or(0) >= 100_000,
        "rows checking Python's own string: {per_tag:?}"
    );
    for tag in ["posexp", "underflow", "underflow-zero", "zero", "div0"] {
        assert!(per_tag.contains_key(tag), "no {tag} rows: {per_tag:?}");
    }
}

/// `{per # total}` over `units`, against beancount's
/// `(total + per * |units|) / |units|` evaluated by Python step by step.
#[test]
fn exact_compound_cost_on_every_fixture_row() {
    let text = fixture("compound.txt.gz");
    let mut rows = 0usize;
    let mut checked_python_string = 0usize;
    for line in text.lines() {
        let f: Vec<&str> = line.split(' ').collect();
        let [per, total, units, _reference, tag] = f[..] else {
            panic!("malformed fixture row: {line:?}");
        };
        let d = |s: &str| Number::from_str_exact(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        let outcome = CostNumber::compound_per_unit(d(per), d(total), d(units));
        let count = d(units).abs();
        if count.is_zero() {
            assert!(outcome.is_none());
        } else {
            assert_eq!(
                (outcome.unwrap().clone() - d(per).clone()) * count.clone(),
                d(total).clone(),
                "{line}"
            );
        }
        rows += 1;
        checked_python_string += usize::from(tag == "exact-repr");
    }
    assert!(
        rows >= 20_000 && checked_python_string >= 15_000,
        "{rows} rows, {checked_python_string} exact"
    );
}

/// The issue's four ledgers, as beancount 3.2.3 books them.
#[test]
fn py_div_matches_beancount_on_the_issue_ledgers() {
    for (a, b, want) in [
        ("10", "4", "2.5"),
        ("10.00", "4", "2.50"),
        ("10", "3", "(10 / 3)"),
        ("7.5", "3", "2.5"),
    ] {
        let got = Number::from_str(a)
            .unwrap()
            .checked_div(Number::from_str(b).unwrap());
        assert_eq!(
            got.map(|q| q.to_string()).as_deref(),
            Some(want),
            "{a} / {b}"
        );
    }
}

fn any_decimal() -> impl proptest::strategy::Strategy<Value = Number> {
    use proptest::prelude::*;
    (
        -(1i128 << 96) + 1..(1i128 << 96),
        0u32..=28,
        prop_oneof![Just(0u8), Just(1), Just(2)],
    )
        .prop_map(|(m, scale, shape)| match shape {
            // Full-width mantissas, and small ones, where the edges live.
            0 => Number::from_i128_with_scale(m, scale),
            1 => Number::from_i128_with_scale(m % 1000, scale),
            _ => Number::from_i128_with_scale(m % 10, scale),
        })
}

proptest::proptest! {
    #![proptest_config(rustledger_proptest::config!(256))]

    /// Division by a nonzero number is exactly reversible.
    #[test]
    fn checked_div_is_exact(a in any_decimal(), b in any_decimal()) {
        let got=a.checked_div(&b);
        if b.is_zero(){proptest::prop_assert!(got.is_none());}
        else {proptest::prop_assert_eq!(got.unwrap().clone()*b.clone(),a.clone());}
    }
}

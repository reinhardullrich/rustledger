//! Exact numbers in all numeric grammar positions.
use rustledger_core::Directive;
use rustledger_parser::{NumberError, ParseErrorKind, parse};

/// 31 significant digits.
const N: &str = "1234567890123456789012345678901";

const OPENS: &str = "2024-01-01 open Assets:A\n2024-01-01 open Assets:B\n";

/// 32 decimal places: a non-zero amount `rust_decimal` would round to zero
/// (#3229). beancount reads it as `1E-32`.
const TINY: &str = "0.00000000000000000000000000000001";

/// Rounds to a nonzero value if parsed lossily.
const LONG_FRACTION: &str = "1.0000000000000000000000000000001";

#[test]
fn test_parse_accepts_wide_numbers_in_every_context() {
    for n in [N, TINY] {
        assert_every_context_accepts(n);
    }
}

fn assert_every_context_accepts(n: &str) {
    let txn =
        |posting: &str| format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  {posting}\n  Assets:B\n");
    let cases: Vec<(&str, String, &str)> = vec![
        // These two were reported before, with this wording.
        ("amount", txn(&format!("{n} USD")), "amount"),
        ("unit price", txn(&format!("1 HOOL @ {n} USD")), "amount"),
        ("total price", txn(&format!("1 HOOL @@ {n} USD")), "amount"),
        (
            "expression in an amount",
            txn(&format!("1+{n} USD")),
            "amount",
        ),
        ("per-unit cost", txn(&format!("1 HOOL {{{n} USD}}")), "cost"),
        (
            "total cost",
            txn(&format!("1 HOOL {{{{{n} USD}}}}")),
            "cost",
        ),
        (
            "cost with a date",
            txn(&format!("1 HOOL {{{n} USD, 2024-01-01}}")),
            "cost",
        ),
        (
            "compound cost, per-unit side",
            txn(&format!("1 HOOL {{{n} # 1 USD}}")),
            "cost",
        ),
        (
            "compound cost, total side",
            txn(&format!("1 HOOL {{1 # {n} USD}}")),
            "cost",
        ),
        (
            "expression in a cost",
            txn(&format!("1 HOOL {{1+{n} USD}}")),
            "cost",
        ),
        (
            "price directive",
            format!("2024-01-01 price HOOL {n} USD\n"),
            "amount",
        ),
        (
            "negative price directive",
            format!("2024-01-01 price HOOL -{n} USD\n"),
            "amount",
        ),
        (
            "expression in a price directive",
            format!("2024-01-01 price HOOL 1+{n} USD\n"),
            "amount",
        ),
        (
            "balance",
            format!("{OPENS}2024-01-02 balance Assets:A {n} USD\n"),
            "amount",
        ),
        (
            "balance tolerance",
            format!("{OPENS}2024-01-02 balance Assets:A 1 ~ {n} USD\n"),
            "amount",
        ),
        (
            "directive metadata",
            format!("2024-01-01 open Assets:C\n  kk: {n}\n"),
            "metadata value",
        ),
        (
            "metadata amount",
            format!("2024-01-01 open Assets:C\n  kk: {n} USD\n"),
            "metadata value",
        ),
        (
            "expression in metadata",
            format!("2024-01-01 open Assets:C\n  kk: 1+{n}\n"),
            "metadata value",
        ),
        (
            "posting metadata",
            format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  1 USD\n    kk: {n}\n  Assets:B\n"),
            "metadata value",
        ),
        (
            "custom value",
            format!("2024-01-01 custom \"b\" {n} USD\n"),
            "custom value",
        ),
        (
            "expression in a custom value",
            format!("2024-01-01 custom \"b\" 1+{n}\n"),
            "custom value",
        ),
        (
            "pushmeta value",
            format!("pushmeta kk: {n}\n2024-01-01 open Assets:C\npopmeta kk:\n"),
            "pushmeta value",
        ),
    ];
    for (label, src, _) in &cases {
        let result = parse(src);
        assert!(result.errors.is_empty(), "{label}: {:?}", result.errors);
        assert!(!result.directives.is_empty());
    }
}

/// The cost of a posting whose cost number is beyond precision is unknown,
/// as before; the transaction is kept, and the error now says why.
#[test]
fn test_parse_keeps_a_wide_cost() {
    let src = format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  1 HOOL {{{N} USD}}\n  Assets:B\n");
    let result = parse(&src);
    let txn = result
        .directives
        .iter()
        .find_map(|d| match &d.value {
            Directive::Transaction(t) => Some(t),
            _ => None,
        })
        .expect("the transaction is kept");
    let cost = txn.postings[0].cost.as_ref().expect("a cost spec");
    assert_eq!(
        cost.number
            .as_ref()
            .unwrap()
            .per_unit()
            .unwrap()
            .to_string(),
        N
    );
}

/// 28 digits fit, so nothing is reported, wherever the number stands.
#[test]
fn test_parse_accepts_28_digits_in_every_context() {
    let n = "1234567890123456789012345678";
    for src in [
        format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  1 HOOL {{{n} USD}}\n  Assets:B\n"),
        format!("2024-01-01 price HOOL {n} USD\n"),
        format!("{OPENS}2024-01-02 balance Assets:A 1 ~ {n} USD\n"),
        format!("2024-01-01 open Assets:C\n  kk: {n}\n"),
        format!("2024-01-01 custom \"b\" {n} USD\n"),
    ] {
        let result = parse(&src);
        assert!(result.errors.is_empty(), "{src:?}: {:?}", result.errors);
    }
}

/// An expression with no value for another reason keeps its own error and
/// discriminator.
#[test]
fn test_parse_marks_an_unevaluable_expression() {
    for src in [
        format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  1/0 USD\n  Assets:B\n"),
        "2024-01-01 open Assets:C\n  kk: 1/0\n".to_string(),
        "2024-01-01 custom \"b\" 1/0\n".to_string(),
        "pushmeta kk: 1/0\n2024-01-01 open Assets:C\npopmeta kk:\n".to_string(),
    ] {
        let result = parse(&src);
        assert_eq!(result.errors.len(), 1, "{src:?}: {:?}", result.errors);
        let e = &result.errors[0];
        assert_eq!(
            e.number_error,
            Some(NumberError::UnevaluableExpression),
            "{src:?}: {e:?}"
        );
        assert!(
            e.to_string().contains("invalid arithmetic expression in "),
            "{e}"
        );
    }
}

/// On a line beancount reports an error on (here its `Invalid token: '$'`),
/// that error is the line's: the number's does not take its place.
#[test]
fn test_parse_reports_beancounts_error_on_a_line_it_reports() {
    let src = format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  {N} USD $\n  Assets:B\n");
    let result = parse(&src);
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    assert_eq!(
        result.errors[0].kind,
        ParseErrorKind::SyntaxError("unexpected input: invalid token '$'".to_string())
    );
}

#[test]
fn long_literals_retain_all_significant_digits() {
    for n in [
        LONG_FRACTION,
        "0.9990799999999999680966311643715016543865203857421875",
        "0.00000000000000000000000000015",
    ] {
        let src = format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  {n} USD\n  Assets:B\n");
        let result = parse(&src);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        let Directive::Transaction(tx) = &result.directives.last().unwrap().value else {
            panic!("transaction")
        };
        assert_eq!(tx.postings[0].amount().unwrap().number.to_string(), n);
    }
}

#[test]
fn test_parse_accepts_exact_fractions_including_trailing_zeros() {
    for (n, expected) in [
        (
            "0.0000000000000000000000000001",
            "0.0000000000000000000000000001",
        ),
        ("1.000000000000000000000000000000", "1"),
        ("0.000000000000000000000000000000", "0"),
        (
            "1,234,567,890.123456789012345678",
            "1234567890.123456789012345678",
        ),
    ] {
        let src = format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  {n} USD\n  Assets:B\n");
        let result = parse(&src);
        assert!(result.errors.is_empty(), "{n}: {:?}", result.errors);
        let number = result
            .directives
            .iter()
            .find_map(|d| match &d.value {
                Directive::Transaction(t) => t.postings[0].amount().map(|a| a.number.clone()),
                _ => None,
            })
            .expect("the posting's amount");
        assert_eq!(number.normalize().to_string(), expected, "{n}");
    }
}

/// A non-zero amount is never loaded as zero (#3229): `1E-32 USD` used to
/// load as `0E-28 USD`. The posting keeps no amount and the error says why;
/// the number is not replaced by a rounded one.
///
/// The negative posting is the sign case. Rounding cannot flip a sign (the
/// `NUMBER` token is unsigned and its magnitude never rounds below zero), so
/// the only wrong sign it could produce is a negative zero, and that is the
/// same become-zero error, at the number.
#[test]
fn test_parse_does_not_load_a_tiny_amount_as_zero() {
    let src =
        format!("{OPENS}2024-01-02 * \"t\"\n  Assets:A  {TINY} USD\n  Assets:B -{TINY} USD\n");
    let result = parse(&src);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    for d in &result.directives {
        if let Directive::Transaction(t) = &d.value {
            for p in &t.postings {
                assert!(
                    p.amount()
                        .is_some_and(|a| a.number.abs().to_string() == TINY),
                    "a zero amount was loaded: {p:?}"
                );
            }
        }
    }
}

#[test]
fn arithmetic_must_not_erase_digits() {
    for expr in [
        "0.000000000000000001 * 0.00000000001",
        "0.000000000000000001 * 0.00000000009",
        "10000000000000000000000000000 + 0.01",
        "10000000000000000000000000000 - 0.01",
    ] {
        for amount in [
            format!("({expr}) USD"),
            format!("1 ABC @ ({expr}) USD"),
            format!("1 ABC {{({expr}) USD}}"),
            format!("1 ABC {{1 # ({expr}) USD}}"),
            format!("1 ABC {{({expr}) # 1 USD}}"),
        ] {
            let input =
                format!("{OPENS}2024-01-02 * \"arithmetic\"\n  Assets:A  {amount}\n  Assets:B\n");
            let result = parse(&input);
            assert!(result.errors.is_empty(), "{amount}: {:?}", result.errors);
            let Directive::Transaction(tx) = &result.directives.last().unwrap().value else {
                panic!("transaction")
            };
            let p = &tx.postings[0];
            assert!(p.amount().is_some());
            if amount.contains('@') {
                assert!(p.price.is_some());
            }
            if amount.contains('{') {
                assert!(p.cost.as_ref().unwrap().number.is_some());
            }
        }
    }
    for expr in [
        "0.000000000000000001 * 0.0000000001",
        "0.000 * 1.10",
        "0.10 + 0.20",
        "0.30 - 0.10",
    ] {
        let input =
            format!("{OPENS}2024-01-02 * \"exact\"\n  Assets:A  ({expr}) USD\n  Assets:B\n");
        assert!(parse(&input).errors.is_empty(), "{expr}");
    }
}

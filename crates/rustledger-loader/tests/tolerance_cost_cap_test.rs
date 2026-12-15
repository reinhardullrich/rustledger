//! Legacy cost settings never change a residual.
use rustledger_core::Directive;
use rustledger_core::Number;
use rustledger_loader::{Ledger, LoadOptions, load};
use std::io::Write;
use std::str::FromStr;

fn load_source(source: &str) -> Ledger {
    let mut f = tempfile::Builder::new()
        .prefix("tolerance-cost-cap-")
        .suffix(".beancount")
        .tempfile()
        .expect("create tempfile");
    f.write_all(source.as_bytes()).expect("write fixture");
    load(f.path(), &LoadOptions::default()).expect("the ledger loads")
}

const FROM_COST: &str = "option \"infer_tolerance_from_cost\" \"TRUE\"\n";

const OPENS: &str = "\
2026-01-01 open Assets:Broker
2026-01-01 open Assets:Cash
";

/// Whether the one transaction `postings` make balances, under `options`
/// (on top of `infer_tolerance_from_cost`).
fn balances(options: &str, postings: &str) -> bool {
    let ledger = load_source(&format!(
        "{FROM_COST}{options}{OPENS}\n2026-01-02 * \"t\"\n{postings}"
    ));
    let other: Vec<&str> = ledger
        .errors
        .iter()
        .map(|e| e.message.as_str())
        .filter(|m| !m.contains("does not balance"))
        .collect();
    assert!(other.is_empty(), "unexpected errors: {other:#?}");
    ledger.errors.is_empty()
}
#[test]
fn price_and_cost_annotations_require_exact_cash() {
    for options in [
        "",
        "option \"tolerance_multiplier\" \"3\"\n",
        "option \"inferred_tolerance_default\" \"USD:2\"\n",
        "option \"inferred_tolerance_default\" \"*:2\"\n",
    ] {
        for (position, correct, wrong) in [
            ("10.0 X {100000 USD}", "-1000000", "-999999.6"),
            ("10.0 X @ 100000 USD", "-1000000", "-999998.5"),
            ("1.5 X {2 USD}", "-3", "-2.92"),
            ("1.5 X @@ 3 USD", "-3", "-2.92"),
            ("1.5 X {{300 USD}}", "-300", "-299.6"),
            ("1.5 X {100 # 10 USD}", "-160", "-159.4"),
            ("1.5 X {100 USD} @ 120 USD", "-150", "-149.1"),
            (
                "1.0 X {100 USD}\n  Assets:Broker  1.0 Y {100 USD}\n  Assets:Broker  1.0 Z {100 USD}",
                "-300",
                "-298.8",
            ),
        ] {
            let check = |cash| {
                balances(
                    options,
                    &format!("  Assets:Broker  {position}\n  Assets:Cash  {cash} USD\n"),
                )
            };
            assert!(check(correct));
            assert!(!check(wrong));
        }
    }
}
#[test]
fn interpolation_is_exact_for_costs_and_prices() {
    let ledger = load_source(&format!(
        "{FROM_COST}{OPENS}\
         2026-01-02 * \"capped\"\n  Assets:Broker  1.5 X {{200.0001 USD}}\n  Assets:Cash\n\
         2026-01-02 * \"uncapped\"\n  Assets:Broker  1.5 Y {{2.0001 USD}}\n  Assets:Cash\n\
         2026-01-02 * \"total cost\"\n  Assets:Broker  1.5 Z {{{{300.00015 USD}}}}\n  Assets:Cash\n\
         2026-01-02 * \"total price\"\n  Assets:Broker  1.5 W @@ 300.00015 USD\n  Assets:Cash\n\
         2026-01-02 * \"unit price\"\n  Assets:Broker  1.5 V @ 200.0001 USD\n  Assets:Cash\n"
    ));
    assert!(ledger.errors.is_empty(), "{:#?}", ledger.errors);
    let filled: Vec<(String, Number)> = ledger
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Transaction(t) => Some(t),
            _ => None,
        })
        .map(|t| {
            let cash = t
                .postings
                .iter()
                .find(|p| p.account.as_str() == "Assets:Cash")
                .and_then(|p| p.amount())
                .expect("Assets:Cash filled");
            (t.narration.to_string(), cash.number.clone())
        })
        .collect();
    let d = |s: &str| Number::from_str(s).unwrap();
    assert_eq!(
        filled,
        vec![
            ("capped".to_string(), d("-300.00015")),
            ("uncapped".to_string(), d("-3.00015")),
            ("total cost".to_string(), d("-300.00015")),
            ("total price".to_string(), d("-300.00015")),
            ("unit price".to_string(), d("-300.00015")),
        ]
    );
}

#[test]
fn currency_only_and_empty_specs_agree() {
    let ledger = load_source(&format!(
        "{FROM_COST}{OPENS}\
         2026-01-01 * \"buy\"\n  Assets:Broker  10.5 X {{2.0001 USD}}\n  Assets:Cash  -21.00105 USD\n\
         2026-01-01 * \"buy\"\n  Assets:Broker  10.5 Y {{2.0001 USD}}\n  Assets:Cash  -21.00105 USD\n\
         2026-01-02 * \"currency only\"\n  Assets:Broker  -5.5 X {{USD}}\n  Assets:Cash\n\
         2026-01-02 * \"empty\"\n  Assets:Broker  -5.5 Y {{}}\n  Assets:Cash\n"
    ));
    assert!(ledger.errors.is_empty(), "{:#?}", ledger.errors);
    let sold: Vec<(String, Number)> = ledger
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Transaction(t) if t.narration.as_str() != "buy" => Some(t),
            _ => None,
        })
        .map(|t| {
            let cash = t
                .postings
                .iter()
                .find(|p| p.account.as_str() == "Assets:Cash")
                .and_then(|p| p.amount())
                .expect("Assets:Cash filled");
            (t.narration.to_string(), cash.number.clone())
        })
        .collect();
    let d = |s: &str| Number::from_str(s).unwrap();
    assert_eq!(
        sold,
        vec![
            ("currency only".to_string(), d("11.00055")),
            ("empty".to_string(), d("11.00055")),
        ]
    );
}

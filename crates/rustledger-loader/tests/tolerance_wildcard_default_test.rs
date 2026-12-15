//! Legacy defaults have no effect on validation or interpolation.
use rustledger_core::Directive;
use rustledger_core::Number;
use rustledger_loader::{Ledger, LoadOptions, load};
use std::io::Write;
use std::str::FromStr;

fn load_source(source: &str) -> Ledger {
    let mut f = tempfile::Builder::new()
        .prefix("tolerance-wildcard-")
        .suffix(".beancount")
        .tempfile()
        .expect("create tempfile");
    f.write_all(source.as_bytes()).expect("write fixture");
    load(f.path(), &LoadOptions::default()).expect("the ledger loads")
}

const OPENS: &str = "\
2026-01-01 open Assets:A
2026-01-01 open Assets:B
2026-01-01 open Assets:Eur
2026-01-01 open Assets:Stock
";

/// The residual messages of the ledger's unbalanced transactions.
fn imbalances(options: &str, body: &str) -> Vec<String> {
    let ledger = load_source(&format!("{options}\n{OPENS}{body}"));
    let other: Vec<String> = ledger
        .errors
        .iter()
        .filter(|e| !e.message.contains("does not balance"))
        .map(|e| e.message.clone())
        .collect();
    assert!(other.is_empty(), "unexpected errors: {other:#?}");
    ledger.errors.iter().map(|e| e.message.clone()).collect()
}

const STAR: &str = "option \"inferred_tolerance_default\" \"*:0.05\"";

#[test]
fn named_and_wildcard_defaults_cannot_hide_a_difference() {
    for opt in [
        "",
        STAR,
        "option \"inferred_tolerance_default\" \"*:2\"",
        "option \"inferred_tolerance_default\" \"*:2\"\noption \"inferred_tolerance_default\" \"USD:0.05\"",
    ] {
        for (units, cash) in [
            ("10.00", "-9.96"),
            ("10", "-9"),
            ("10.0", "-9.99"),
            ("10", "-10.00"),
        ] {
            let body =
                format!("2026-01-02 * \"t\"\n  Assets:A  {units} USD\n  Assets:B  {cash} USD\n");
            assert_eq!(imbalances(opt, &body).len(), usize::from(cash != "-10.00"));
        }
        for cost in ["10.00", "10.04", "10.06"] {
            let body = format!(
                "2026-01-02 * \"t\"\n  Assets:Eur  -5 EUR @ 2.00 USD\n  Assets:Stock  1 GGG {{{cost} USD}}\n"
            );
            assert_eq!(imbalances(opt, &body).len(), usize::from(cost != "10.00"));
        }
    }
}
#[test]
fn interpolation_preserves_all_digits_with_a_wildcard() {
    let ledger = load_source(&format!(
        "{STAR}\n{OPENS}\
         2026-01-02 * \"cents\"\n  Assets:A  10.00 USD\n  Assets:Eur  3 EUR @ 1.1111 USD\n  Assets:B\n\
         2026-01-02 * \"whole\"\n  Assets:A  10 USD\n  Assets:Eur  3 EUR @ 1.1111 USD\n  Assets:B\n\
         2026-01-02 * \"price only\"\n  Assets:Eur  -5 EUR @ 1.1111 USD\n  Assets:B\n\
         2026-01-02 * \"cost only\"\n  Assets:Stock  3 HOOL {{1.1111 USD}}\n  Assets:B\n"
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
            let b = t
                .postings
                .iter()
                .find(|p| p.account.as_str() == "Assets:B")
                .and_then(|p| p.amount())
                .expect("Assets:B filled");
            (t.narration.to_string(), b.number.clone())
        })
        .collect();
    let d = |s| Number::from_str(s).unwrap();
    assert_eq!(
        filled,
        [
            ("cents".to_string(), d("-13.3333")),
            ("whole".to_string(), d("-13.3333")),
            ("price only".to_string(), d("5.5555")),
            ("cost only".to_string(), d("-3.3333")),
        ]
    );
    // The scale too: beancount prints `-13.33` and `-13.3`.
    assert_eq!(filled[0].1.to_string(), "-13.3333");
}

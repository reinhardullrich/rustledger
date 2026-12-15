//! A lot bought at a total or compound cost (`{{T}}`, `{a # b}`) is weighed
//! at its exact total when it is sold whole, as a total price is (#2831): the
//! balance is checked exactly, never against the rounded per-unit cost.
//!
//! Both pinned here are documented in `docs/reference/compatibility.md`
//! ("Total Prices and Total Costs That Do Not Divide Evenly").

use rustledger_core::Directive;
use rustledger_loader::{Ledger, LoadOptions, load};
use std::io::Write;

fn load_source(source: &str) -> Ledger {
    let mut f = tempfile::Builder::new()
        .prefix("exact-lot-total-")
        .suffix(".beancount")
        .tempfile()
        .expect("create tempfile");
    f.write_all(source.as_bytes()).expect("write fixture");
    load(f.path(), &LoadOptions::default()).expect("the ledger loads")
}

/// The gain must include the last half cent of the compound lot's basis.
#[test]
fn a_whole_sale_of_a_compound_lot_balances_with_the_exact_gain() {
    let ledger = load_source(
        "2024-01-01 open Assets:Cash
2024-01-01 open Income:Gains
2024-01-02 open Assets:Broker
2024-01-02 *
  Assets:Broker  4 VTI {125.51 USD, \"lot1\"}
  Assets:Broker  19.25 VTI {94.94 # 3.83 USD}
  Assets:Cash
2024-01-05 *
  Assets:Broker  -23.25 VTI {} @ 163.92 USD
  Assets:Cash  3811.14 USD
  Income:Gains
",
    );
    assert!(ledger.errors.is_empty(), "{:?}", ledger.errors);
}

/// A stated gain that leaves 0.015 USD unbalanced must fail.
#[test]
fn a_stated_gain_that_leaves_a_residual_is_an_error() {
    let ledger = load_source(
        "2024-01-01 open Assets:Cash
2024-01-01 open Income:Gains
2024-01-02 open Assets:Broker
2024-01-02 *
  Assets:Broker  4 VTI {125.51 USD, \"lot1\"}
  Assets:Broker  19.25 VTI {94.94 # 3.83 USD}
  Assets:Cash
2024-01-05 *
  Assets:Broker  -23.25 VTI {} @ 163.92 USD
  Assets:Cash  3811.14 USD
  Income:Gains  -1477.66 USD
",
    );
    let codes: Vec<&str> = ledger.errors.iter().map(|e| e.code.as_str()).collect();
    assert_eq!(codes, ["E3001"], "{:?}", ledger.errors);
}

/// The deliberate half: an elided gain interpolated from the exact total.
/// `17.125 ACME {286.04 # 2.75 USD}` sold whole at `80.23` against `1373.94`
/// cash leaves a gain of exactly `3527.245`, which rounds half-even to
/// `3527.24`. Beancount weighs its rounded per-unit cost, making the gain
/// `3527.245000000000000000000001`, and books `3527.25`.
#[test]
fn an_interpolated_gain_preserves_a_half_cent() {
    let ledger = load_source(
        "2024-01-01 open Assets:Cash
2024-01-01 open Income:Gains
2024-01-09 open Assets:Broker
2024-01-09 *
  Assets:Broker  17.125 ACME {286.04 # 2.75 USD}
  Assets:Cash
2024-01-12 *
  Assets:Broker  -17.125 ACME {} @ 80.23 USD
  Assets:Cash  1373.94 USD
  Income:Gains
",
    );
    // The cash is 0.00125 below the quoted proceeds. Report the difference
    // without modifying the exact gain inferred from the settlement.
    let [warning] = ledger.errors.as_slice() else {
        panic!("{:?}", ledger.errors)
    };
    assert_eq!(warning.code, "E3005");
    assert_eq!(warning.severity, rustledger_loader::ErrorSeverity::Warning);
    assert!(warning.message.contains("difference -0.00125 USD"));
    let gain = ledger
        .directives
        .iter()
        .filter_map(|s| match &s.value {
            Directive::Transaction(t) => Some(t),
            _ => None,
        })
        .next_back()
        .and_then(|t| {
            t.postings
                .iter()
                .find(|p| p.value.account.as_str() == "Income:Gains")
        })
        .and_then(|p| p.value.units.as_ref())
        .map(ToString::to_string);
    assert_eq!(
        gain.unwrap()
            .parse::<rustledger_core::Amount>()
            .unwrap()
            .number,
        rustledger_core::Number::new(3527245, 3)
    );
}

#[test]
fn sale_warning_handles_covers_with_and_without_explicit_fees() {
    for (cash, fee, warn) in [
        ("-28", "", true),
        ("-30", "", false),
        ("-31", "  Expenses:Fee 1 USD", false),
        ("-29", "  Expenses:Fee 1 USD", true),
    ] {
        let ledger = load_source(&format!(
            r#"2024-01-01 open Assets:Cash
2024-01-01 open Income:Gains
2024-01-01 open Expenses:Fee
2024-01-01 open Assets:Broker ABC "FIFO"
2024-01-02 * "short"
  Assets:Broker -2 ABC {{20 USD}}
  Assets:Cash
2024-01-03 * "cover"
  Assets:Broker 2 ABC {{}} @@ 30 USD
  Assets:Cash {cash} USD
  Income:Gains
{fee}
"#
        ));
        if warn {
            assert_eq!(ledger.errors.len(), 1, "{:?}", ledger.errors);
            assert_eq!(ledger.errors[0].code, "E3005");
            assert!(ledger.errors[0].message.contains("difference -2 USD"));
        } else {
            assert!(ledger.errors.is_empty(), "{:?}", ledger.errors);
        }
    }
}

#[test]
fn priced_sale_reconciles_separate_expenses() {
    for (cash, warning) in [(71, false), (59, true)] {
        let ledger = load_source(&format!(
            r#"2024-01-01 open Assets:Cash
2024-01-01 open Income:Gains
2024-01-01 open Expenses:Fees
2024-01-01 open Assets:Broker ABC "FIFO"
2024-01-02 * "first"
  Assets:Broker 3 ABC {{10 EUR}}
  Assets:Cash
2024-01-03 * "second"
  Assets:Broker 2 ABC {{20 EUR}}
  Assets:Cash
2024-01-04 * "sale"
  Assets:Broker -4 ABC {{}} @ 18 EUR
  Assets:Cash {cash} EUR
  Expenses:Fees 1 EUR
  Income:Gains
"#
        ));
        assert_eq!(
            ledger.errors.len(),
            usize::from(warning),
            "{:?}",
            ledger.errors
        );
        if warning {
            assert_eq!(ledger.errors[0].code, "E3005");
            assert!(ledger.errors[0].message.contains("difference 12 EUR"));
        }
    }
}

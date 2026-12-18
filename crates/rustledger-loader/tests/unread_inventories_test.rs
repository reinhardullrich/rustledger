//! The loader's booking pass keeps no inventory for an account booking never
//! reads (`rustledger_booking::UnreadInventories`). Every other reader of an
//! account's balance keeps its own, so a ledger whose accounts are skipped
//! must still load exactly as before: balance assertions, pads and closes are
//! judged by the validator's inventories, plugins compute from the booked
//! directives, and lots at cost keep their accounts' inventories in booking.
//!
//! Debug builds also assert, on every load here, that booking reads no
//! skipped account and that every skipped `add` would have succeeded.

use rustledger_booking::UnreadInventories;
use rustledger_core::dec;
use rustledger_core::{Account, Directive};
use rustledger_loader::{Ledger, LoadOptions, load, load_raw};
use std::io::Write;

fn write(source: &str) -> tempfile::NamedTempFile {
    let mut f = tempfile::Builder::new()
        .prefix("unread-")
        .suffix(".beancount")
        .tempfile()
        .expect("create tempfile");
    f.write_all(source.as_bytes()).expect("write fixture");
    f
}

/// The skip the loader's booking pass computes for `file`, and the ledger
/// the loader makes of it.
fn load_with_skip(file: &tempfile::NamedTempFile) -> (UnreadInventories, Ledger) {
    let raw = load_raw(file.path()).expect("load raw");
    let unread = UnreadInventories::of(raw.directives.iter().map(|d| &d.value));
    let options = LoadOptions {
        collect_capital_gains: true,
        ..LoadOptions::default()
    };
    (unread, load(file.path(), &options).expect("load"))
}

fn skips(unread: &UnreadInventories, account: &str) -> bool {
    unread.skips(&Account::from(account))
}

fn codes(ledger: &Ledger) -> Vec<(String, String)> {
    ledger
        .errors
        .iter()
        .map(|e| (e.code.clone(), e.message.clone()))
        .collect()
}

/// Balance assertions, a pad and a close on accounts booking skips: each is
/// judged on the validator's own inventory, so a true assertion holds, a
/// false one reports its exact difference, the pad fills, and a close of a
/// non-empty account is reported.
#[test]
fn test_unread_inventories_balance_pad_close_on_skipped_accounts() {
    let file = write(
        r#"2020-01-01 open Assets:Checking USD
2020-01-01 open Assets:Savings USD
2020-01-01 open Equity:Opening USD
2020-01-01 open Expenses:Food USD

2020-01-01 pad Assets:Savings Equity:Opening

2020-01-02 * "groceries"
  Assets:Checking  -12.50 USD
  Expenses:Food     12.50 USD

2020-01-03 balance Assets:Savings 100.00 USD
2020-01-03 balance Assets:Checking -12.50 USD
2020-01-03 balance Expenses:Food 99.00 USD

2020-01-04 close Expenses:Food
"#,
    );
    let (unread, ledger) = load_with_skip(&file);
    for account in [
        "Assets:Checking",
        "Assets:Savings",
        "Equity:Opening",
        "Expenses:Food",
    ] {
        assert!(skips(&unread, account), "{account} should be skipped");
    }
    // Only the false assertion and the close: the pad filled Savings, and
    // Checking holds what it was asserted to.
    assert_eq!(
        codes(&ledger),
        [
            (
                "E2001".to_string(),
                "Balance failed for Expenses:Food: expected 99.00 USD, got 12.50 USD".to_string()
            ),
            (
                "E1004".to_string(),
                "Cannot close account Expenses:Food with non-zero balance".to_string()
            ),
        ]
    );
    let discrepancy = &ledger.balance_discrepancies;
    assert_eq!(discrepancy.len(), 1);
    assert_eq!(discrepancy[0].amount.number, dec!(-86.50));
}

/// Lots at cost: the stock account (and the account whose cash leg is
/// elided) keep their inventories; the sale still matches its lot, realizes
/// its gain, and the assertion on the skipped cash account holds.
#[test]
fn test_unread_inventories_at_cost_accounts_are_kept() {
    let file = write(
        r#"2020-01-01 open Assets:Stock HOOL "FIFO"
2020-01-01 open Assets:Cash USD
2020-01-01 open Income:Gains USD

2020-01-02 * "buy"
  Assets:Stock   10 HOOL {100 USD}
  Assets:Cash  -1000 USD

2020-01-03 * "sell"
  Assets:Stock   -4 HOOL {} @ 110 USD
  Assets:Cash    440 USD
  Income:Gains

2020-01-04 balance Assets:Cash -560 USD
2020-01-04 balance Assets:Stock 6 HOOL
"#,
    );
    let (unread, ledger) = load_with_skip(&file);
    assert!(!skips(&unread, "Assets:Stock"));
    assert!(!skips(&unread, "Income:Gains"));
    assert!(skips(&unread, "Assets:Cash"));
    assert!(ledger.errors.is_empty(), "{:?}", codes(&ledger));
    assert_eq!(ledger.capital_gains.len(), 1);
    let gains: Vec<_> = ledger
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Transaction(t) => t
                .postings
                .iter()
                .find(|p| p.account.as_str() == "Income:Gains")
                .and_then(|p| p.amount().cloned()),
            _ => None,
        })
        .collect();
    assert_eq!(gains.len(), 1);
    assert_eq!(gains[0].number, dec!(-40));
}

/// A ledger with plugins configured skips as one without: booking's engine
/// is dropped before the regular plugins run, so no plugin can read it.
/// Both proposed changes must be rejected even when booking skips inventories.
#[test]
fn test_unread_inventories_with_plugins_configured() {
    let file = write(
        r#"plugin "beancount.plugins.implicit_prices"
plugin "beancount.plugins.check_closing"

2020-01-01 open Assets:Bank USD
2020-01-01 open Assets:Euro EUR
2020-01-01 open Expenses:Fees USD

2020-01-02 * "fx"
  Assets:Euro    90.00 EUR @ 1.10 USD
  Assets:Bank   -99.00 USD

2020-01-03 * "fee, then close"
  Assets:Bank    -1.00 USD
  Expenses:Fees   1.00 USD
    closing: TRUE
"#,
    );
    let (unread, ledger) = load_with_skip(&file);
    for account in ["Assets:Bank", "Assets:Euro", "Expenses:Fees"] {
        assert!(skips(&unread, account), "{account} should be skipped");
    }
    let prices: Vec<_> = ledger
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Price(p) => Some((p.currency.to_string(), p.amount.number.clone())),
            _ => None,
        })
        .collect();

    assert!(prices.is_empty());
    let errors = codes(&ledger);
    assert_eq!(
        errors
            .iter()
            .map(|(code, _)| code.as_str())
            .collect::<Vec<_>>(),
        ["PLUGIN_WRITE", "PLUGIN_WRITE"]
    );
    for name in ["implicit_prices", "check_closing"] {
        assert!(
            errors.iter().any(|(_, message)| message.contains(name)),
            "{errors:?}"
        );
    }
}

#[test]
fn test_unread_inventories_across_promotion() {
    let file = write(
        r#"2020-01-01 open Assets:A
2020-01-01 open Assets:B

2020-01-02 * "max"
  Assets:A   79228162514264337593543950335 USD
  Assets:B  -79228162514264337593543950335 USD

2020-01-03 * "past it"
  Assets:A   1 USD
  Assets:B  -1 USD
"#,
    );
    let (unread, ledger) = load_with_skip(&file);
    assert!(skips(&unread, "Assets:A"));
    assert!(ledger.booking_refused.is_empty(), "{:?}", codes(&ledger));
}

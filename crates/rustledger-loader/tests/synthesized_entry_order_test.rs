//! Rejected account insertions cannot change the order of written entries.

use rustledger_core::Directive;
use rustledger_loader::{LoadOptions, load};
use std::io::Write;

fn opens_in_order(source: &str) -> Vec<String> {
    let mut f = tempfile::Builder::new()
        .prefix("synth-order-")
        .suffix(".beancount")
        .tempfile()
        .expect("create tempfile");
    f.write_all(source.as_bytes()).expect("write fixture");
    let ledger = load(f.path(), &LoadOptions::default()).expect("the ledger loads");
    assert!(ledger.errors.iter().any(|e| e.code == "PLUGIN_WRITE"));
    ledger
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Open(o) => Some(o.account.to_string()),
            _ => None,
        })
        .collect()
}

#[test]
fn auto_accounts_cannot_insert_a_same_day_open() {
    let opens = opens_in_order(
        "plugin \"beancount.plugins.auto_accounts\"\n\
         2024-01-01 open Assets:Cash\n\
         2024-01-01 * \"x\"\n  Assets:Cash  -1 USD\n  Expenses:Food\n",
    );
    assert_eq!(opens, ["Assets:Cash"]);
}

#[test]
fn written_entries_keep_file_order_around_an_inserted_one() {
    let opens = opens_in_order(
        "plugin \"beancount.plugins.auto_accounts\"\n\
         2024-01-01 open Assets:Zeta\n\
         2024-01-01 open Assets:Alpha\n\
         2024-01-01 * \"x\"\n  Assets:Zeta  -1 USD\n  Expenses:Food\n",
    );
    assert_eq!(opens, ["Assets:Zeta", "Assets:Alpha"]);
}

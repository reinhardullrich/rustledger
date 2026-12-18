//! Plugin checks are exact even when old input options are present.
//! bean-check; the comment on each gives what it reports.

use rustledger_core::Directive;
use rustledger_loader::{Ledger, LoadOptions, load};

fn load_source(source: &str) -> Ledger {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("main.beancount");
    std::fs::write(&path, source).expect("write fixture");
    load(&path, &LoadOptions::default()).expect("the ledger loads")
}

fn messages(ledger: &Ledger) -> Vec<&str> {
    ledger.errors.iter().map(|e| e.message.as_str()).collect()
}

/// Every posting of the loaded ledger still carrying the mark.
fn marked(ledger: &Ledger) -> Vec<String> {
    ledger
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Transaction(t) => Some(t),
            _ => None,
        })
        .flat_map(|t| t.postings.iter())
        .filter(|p| p.meta.contains_key(rustledger_core::AUTOMATIC_META))
        .map(|p| p.account.to_string())
        .collect()
}

const OPEN: &str = "2024-01-01 open Assets:Cash\n2024-01-01 open Assets:Stock\n\
                    2024-01-01 open Income:Gains\n";

/// beancount: cash booking computes as `40.0` gives no slack (it skips an
/// `__automatic__` posting), so 39.99 against 40.0 fails; the same cash
/// written allows 0.1 and passes. Plugins saw no mark before #2653, so
/// rledger passed both.
#[test]
fn sellgains_checks_written_and_interpolated_amounts_equally() {
    let ledger = load_source(&format!(
        "plugin \"beancount.plugins.sellgains\"\n{OPEN}\
         2024-01-02 * \"buy\"\n  Assets:Stock  10 AAA {{10.0 USD}}\n  Assets:Cash  -100.0 USD\n\
         2024-01-05 * \"interpolated cash\"\n  Assets:Stock  -3 AAA {{10.0 USD}} @ 13.33 USD\n  \
         Assets:Cash\n  Income:Gains  -10 USD\n\
         2024-01-06 * \"written cash\"\n  Assets:Stock  -3 AAA {{10.0 USD}} @ 13.33 USD\n  \
         Assets:Cash  40.0 USD\n  Income:Gains  -10 USD\n"
    ));
    assert_eq!(
        messages(&ledger),
        ["Invalid price vs. proceeds/gains: (39.99 USD) vs. (40.0 USD); difference: (-0.01 USD)";
            2]
    );
    assert_eq!(ledger.errors[0].location.as_ref().map(|l| l.line), Some(8));
    // The marks went with the plugins.
    assert!(marked(&ledger).is_empty(), "{:?}", marked(&ledger));
}

#[test]
fn sellgains_rejects_all_unexplained_differences() {
    let ledger = load_source(&format!(
        "option \"tolerance_multiplier\" \"5\"\nplugin \"beancount.plugins.sellgains\"\n{OPEN}\
         2024-01-02 * \"buy\"\n  Assets:Stock  10 AAA {{100 USD}}\n  Assets:Cash  -1000 USD\n\
         2024-01-05 * \"within\"\n  Assets:Stock  -2 AAA {{100 USD}} @ 150 USD\n  \
         Assets:Cash  300.04 USD\n  Income:Gains\n\
         2024-01-06 * \"beyond\"\n  Assets:Stock  -2 AAA {{100 USD}} @ 150 USD\n  \
         Assets:Cash  300.11 USD\n  Income:Gains\n"
    ));
    assert_eq!(
        messages(&ledger),
        [
            "Invalid price vs. proceeds/gains: (300 USD) vs. (300.04 USD); difference: (-0.04 USD)",
            "Invalid price vs. proceeds/gains: (300 USD) vs. (300.11 USD); difference: (-0.11 USD)"
        ]
    );
}

#[test]
fn plugins_only_receive_exact_comparison_settings() {
    let ledger = load_source(
        "option \"inferred_tolerance_default\" \"USD:0.003\"\n\
         option \"inferred_tolerance_default\" \"*:0.5\"\n\
         option \"inferred_tolerance_default\" \"EUR:0.01\"\n\
         option \"tolerance_multiplier\" \"0.6\"\n\
         option \"infer_tolerance_from_cost\" \"TRUE\"\n",
    );
    let options = ledger.options.plugin_options();
    let encoded = serde_json::to_value(options).unwrap();
    assert_eq!(
        encoded,
        serde_json::to_value(load_source("").options.plugin_options()).unwrap()
    );
    assert!(!encoded.to_string().contains("tolerance"));
}

/// Refused split postings cannot introduce interpolation marks.
#[test]
fn refused_plugin_marks_never_enter_book() {
    let ledger = load_source(
        "plugin \"split_expenses\" \"Martin Caroline\"\n\
         2024-01-01 open Assets:Cash\n2024-01-01 open Expenses:Food\n\
         2024-01-01 open Expenses:Food:Martin\n2024-01-01 open Expenses:Food:Caroline\n\
         2024-01-02 * \"dinner\"\n  Expenses:Food  10.00 USD\n  Assets:Cash\n",
    );
    let accounts: Vec<String> = ledger
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Transaction(t) => Some(t),
            _ => None,
        })
        .flat_map(|t| t.postings.iter().map(|p| p.account.to_string()))
        .collect();

    assert_eq!(accounts, ["Expenses:Food", "Assets:Cash"]);
    assert_eq!(ledger.errors.len(), 1);
    assert_eq!(ledger.errors[0].code, "PLUGIN_WRITE");
    assert!(marked(&ledger).is_empty());
}

/// No marks survive an ordinary load or a rejected automatic open.
#[test]
fn test_unmarked_ledger_carries_no_mark() {
    let source = "2024-01-01 open Assets:Cash\n2024-01-01 open Expenses:Food\n\
                  2024-01-02 * \"dinner\"\n  Expenses:Food  10.00 USD\n  Assets:Cash\n\
                  2024-01-03 * \"lunch\"\n  Expenses:Food  4 EUR @@ 4.40 USD\n  Assets:Cash\n";
    let ledger = load_source(source);
    assert_eq!(messages(&ledger), Vec::<&str>::new());
    assert!(marked(&ledger).is_empty(), "{:?}", marked(&ledger));

    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("main.beancount");
    std::fs::write(
        &path,
        "2024-01-02 * \"dinner\"\n  Expenses:Food  10.00 USD\n  Assets:Cash\n",
    )
    .expect("write fixture");
    let options = LoadOptions {
        auto_accounts: true,
        ..LoadOptions::default()
    };
    let ledger = load(&path, &options).expect("the ledger loads");
    assert_eq!(
        ledger
            .errors
            .iter()
            .map(|e| e.code.as_str())
            .collect::<Vec<_>>(),
        ["PLUGIN_WRITE", "E1001", "E1001"]
    );
    assert!(
        !ledger
            .directives
            .iter()
            .any(|d| matches!(d.value, Directive::Open(_)))
    );
    assert!(marked(&ledger).is_empty(), "{:?}", marked(&ledger));
}

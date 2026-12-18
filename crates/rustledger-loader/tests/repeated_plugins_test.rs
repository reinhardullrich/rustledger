//! Run each resolved implementation once per runtime and configuration.
//! Follow the first declaration in breadth-first file order, including
//! declarations in included files. Count write refusals for implicit_prices
//! and missing commodity findings for check_commodity.

#![cfg(all(feature = "validation", feature = "plugins"))]

use rustledger_core::Directive;
use rustledger_loader::{Ledger, LoadOptions, VirtualFileSystem, load_with_fs};
use std::path::Path;

/// The undeclared commodity and a priced posting each trigger a finding.
const BUY: &str = "2024-01-01 open Assets:Cash\n2024-01-01 open Assets:Stock\n\
    2024-01-01 commodity USD\n\
    2024-01-02 * \"buy\"\n  Assets:Stock  1 HOOL @ 10 USD\n  Assets:Cash\n";

const IMPLICIT_PRICES: &str = "plugin \"beancount.plugins.implicit_prices\"\n";
const CHECK_COMMODITY: &str = "plugin \"beancount.plugins.check_commodity\"\n";

fn load_files(files: &[(&str, &str)]) -> Ledger {
    let mut vfs = VirtualFileSystem::new();
    for (name, text) in files {
        vfs.add_file(*name, *text);
    }
    load_with_fs(
        Path::new("main.beancount"),
        &LoadOptions::default(),
        Box::new(vfs),
    )
    .expect("loads")
}

fn refused_prices(ledger: &Ledger) -> usize {
    assert!(
        !ledger
            .directives
            .iter()
            .any(|d| matches!(d.value, Directive::Price(_)))
    );
    ledger
        .errors
        .iter()
        .filter(|e| e.code == "PLUGIN_WRITE" && e.message.contains("implicit_prices"))
        .count()
}

fn missing_commodity(ledger: &Ledger) -> usize {
    ledger
        .errors
        .iter()
        .filter(|e| {
            e.message
                .starts_with("Missing Commodity directive for 'HOOL'")
        })
        .count()
}

/// The plugins as they run: `(name, config)`.
fn run_order(ledger: &Ledger) -> Vec<(String, Option<String>)> {
    rustledger_loader::plugins_in_run_order(&ledger.plugins, &ledger.source_map)
        .into_iter()
        .map(|p| (p.name.clone(), p.config.clone()))
        .collect()
}

/// The plugins declared in the main file and again in an include run once:
/// one refused price write and one missing-commodity error.
#[test]
fn test_load_plugin_in_main_and_include_runs_once() {
    let main = format!("{IMPLICIT_PRICES}{CHECK_COMMODITY}include \"sub.beancount\"\n{BUY}");
    let sub = format!("{IMPLICIT_PRICES}{CHECK_COMMODITY}");
    let ledger = load_files(&[("main.beancount", &main), ("sub.beancount", &sub)]);
    assert_eq!(refused_prices(&ledger), 1, "{:?}", ledger.directives);
    assert_eq!(missing_commodity(&ledger), 1, "{:?}", ledger.errors);
    // The declarations are all kept; the run takes each once.
    assert_eq!(ledger.plugins.len(), 4);
    assert_eq!(
        run_order(&ledger),
        [
            ("beancount.plugins.implicit_prices".to_string(), None),
            ("beancount.plugins.check_commodity".to_string(), None),
        ]
    );
}

/// A repeat two includes deep, and one in a sibling include, run once too:
/// `main` includes `x` then `y`, `x` includes `z`, and all four declare the
/// plugins.
#[test]
fn test_load_plugin_in_nested_includes_runs_once() {
    let main = format!(
        "{IMPLICIT_PRICES}include \"x.beancount\"\ninclude \"y.beancount\"\n{CHECK_COMMODITY}{BUY}"
    );
    let x = format!("include \"z.beancount\"\n{IMPLICIT_PRICES}{CHECK_COMMODITY}");
    let both = format!("{CHECK_COMMODITY}{IMPLICIT_PRICES}");
    let ledger = load_files(&[
        ("main.beancount", &main),
        ("x.beancount", &x),
        ("y.beancount", &both),
        ("z.beancount", &both),
    ]);
    assert_eq!(refused_prices(&ledger), 1, "{:?}", ledger.directives);
    assert_eq!(missing_commodity(&ledger), 1, "{:?}", ledger.errors);
}

/// A plugin declared only in an included file still runs: the deliberate
/// difference from bean-check 3.2.3, which ignores it.
#[test]
fn test_load_plugin_only_in_include_still_runs_once() {
    let main = format!("include \"sub.beancount\"\n{BUY}");
    let sub = format!("{IMPLICIT_PRICES}{CHECK_COMMODITY}");
    let ledger = load_files(&[("main.beancount", &main), ("sub.beancount", &sub)]);
    assert_eq!(refused_prices(&ledger), 1, "{:?}", ledger.directives);
    assert_eq!(missing_commodity(&ledger), 1, "{:?}", ledger.errors);
}

/// A second configuration needs its own check and its own write refusal.
#[test]
fn test_load_plugin_with_different_config_runs_once_per_config() {
    let other = "plugin \"beancount.plugins.implicit_prices\" \"other\"\n";
    let main = format!("{IMPLICIT_PRICES}include \"sub.beancount\"\n{BUY}");
    let sub = format!("include \"deep.beancount\"\n{other}{IMPLICIT_PRICES}");
    let deep = format!("{other}{IMPLICIT_PRICES}");
    let ledger = load_files(&[
        ("main.beancount", &main),
        ("sub.beancount", &sub),
        ("deep.beancount", &deep),
    ]);
    assert_eq!(refused_prices(&ledger), 2, "{:?}", ledger.directives);
    assert_eq!(
        run_order(&ledger),
        [
            ("beancount.plugins.implicit_prices".to_string(), None),
            (
                "beancount.plugins.implicit_prices".to_string(),
                Some("other".to_string())
            ),
        ]
    );
}

/// The first declaration wins, including within a single file.
#[test]
fn test_load_plugin_repeated_in_one_file_runs_once() {
    let main = format!("{IMPLICIT_PRICES}{IMPLICIT_PRICES}{BUY}");
    let ledger = load_files(&[("main.beancount", &main)]);
    assert_eq!(refused_prices(&ledger), 1, "{:?}", ledger.directives);

    let main = format!("{IMPLICIT_PRICES}{IMPLICIT_PRICES}include \"sub.beancount\"\n{BUY}");
    let sub = format!("{IMPLICIT_PRICES}{IMPLICIT_PRICES}");
    let ledger = load_files(&[("main.beancount", &main), ("sub.beancount", &sub)]);
    assert_eq!(refused_prices(&ledger), 1, "{:?}", ledger.directives);

    // Declared only in an include, twice: it runs from there once.
    let main = format!("include \"sub.beancount\"\n{BUY}");
    let ledger = load_files(&[("main.beancount", &main), ("sub.beancount", &sub)]);
    assert_eq!(refused_prices(&ledger), 1, "{:?}", ledger.directives);
}

/// Registration order is breadth-first. An earlier edit cannot feed a later plugin.
#[test]
fn test_load_included_plugins_run_in_breadth_first_order() {
    let rename = |from: &str, to: &str| {
        format!(
            "plugin \"beancount_reds_plugins.rename_accounts.rename_accounts\" \
             \"{{'{from}': '{to}'}}\"\n"
        )
    };
    let main = "include \"x.beancount\"\ninclude \"y.beancount\"\n\
        2024-01-01 open Assets:A\n2024-01-01 open Equity:O\n\
        2024-01-02 * \"t\"\n  Assets:A  1 USD\n  Equity:O\n";
    let y = rename("Assets:A", "Assets:B");
    let z = rename("Assets:B", "Assets:C");
    let ledger = load_files(&[
        ("main.beancount", main),
        ("x.beancount", "include \"z.beancount\"\n"),
        ("y.beancount", &y),
        ("z.beancount", &z),
    ]);
    let opened: Vec<&str> = ledger
        .directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Open(open) => Some(open.account.as_str()),
            _ => None,
        })
        .collect();
    let calls = run_order(&ledger);
    assert!(calls[0].1.as_deref().unwrap().contains("Assets:A"));
    assert!(calls[1].1.as_deref().unwrap().contains("Assets:C"));
    assert_eq!(
        ledger
            .errors
            .iter()
            .filter(|e| e.code == "PLUGIN_WRITE")
            .count(),
        1
    );
    assert_eq!(opened, ["Assets:A", "Equity:O"], "{:?}", ledger.errors);
}

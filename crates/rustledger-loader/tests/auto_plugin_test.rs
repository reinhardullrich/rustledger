//! `plugin "beancount.plugins.auto"` runs `auto_accounts` and then
//! `implicit_prices`, as beancount's does (`loader.combine_plugins`).
//!
//! Both parts run after booking, where the plugin is declared, as beancount
//! runs them; the reference is expanded into both by
//! `rustledger_plugin::plugin_parts`.
//! It used to be refused as an unsupported Python module (E8004), and then
//! every account it would have opened was reported as never opened.

#![cfg(all(feature = "validation", feature = "plugins"))]

use rustledger_core::Directive;
use rustledger_loader::{Ledger, LoadOptions, VirtualFileSystem, load_with_fs};
use std::path::Path;

fn load_source(text: &str) -> Ledger {
    let mut vfs = VirtualFileSystem::new();
    vfs.add_file("main.beancount", text);
    load_with_fs(
        Path::new("main.beancount"),
        &LoadOptions::default(),
        Box::new(vfs),
    )
    .expect("loads")
}

/// A virtual account or price would change the ledger.
const LEDGER: &str = "2024-01-02 * \"buy\"\n  Assets:Stock  2 HOOL {10 USD} @ 11 USD\n  \
    Assets:Cash  -20 USD\n  Income:Gains\n";

fn assert_read_only(ledger: &Ledger) {
    assert!(opened(ledger).is_empty());
    assert!(
        !ledger
            .directives
            .iter()
            .any(|d| matches!(d.value, Directive::Price(_)))
    );
    for plugin in ["auto_accounts", "implicit_prices"] {
        assert!(
            ledger
                .errors
                .iter()
                .any(|e| e.code == "PLUGIN_WRITE" && e.message.contains(plugin)),
            "{:?}",
            ledger.errors
        );
    }
    assert!(ledger.blocks_queries());
}

#[test]
fn auto_plugin_cannot_open_accounts_or_create_prices() {
    for name in ["beancount.plugins.auto", "auto"] {
        assert_read_only(&load_source(&format!("plugin \"{name}\"\n{LEDGER}")));
    }
}

#[test]
fn test_auto_plugin_ledger_needs_the_plugin() {
    let ledger = load_source(LEDGER);
    assert!(
        ledger.errors.iter().any(|e| e.code == "E1001"),
        "{:?}",
        ledger.errors
    );
}

#[test]
fn auto_flag_cannot_open_accounts_or_create_prices() {
    let mut vfs = VirtualFileSystem::new();
    vfs.add_file("main.beancount", LEDGER);
    let options = LoadOptions {
        auto_accounts: true,
        ..LoadOptions::default()
    };
    let ledger = load_with_fs(Path::new("main.beancount"), &options, Box::new(vfs)).expect("loads");
    assert_read_only(&ledger);
}

fn opened(ledger: &Ledger) -> Vec<String> {
    ledger
        .directives
        .iter()
        .filter_map(|s| match &s.value {
            Directive::Open(o) => Some(o.account.to_string()),
            _ => None,
        })
        .collect()
}

#[test]
fn test_auto_accounts_opens_nothing_for_a_transaction_booking_refuses() {
    let ledger = load_source(
        "plugin \"beancount.plugins.auto_accounts\"\n\
         2024-01-02 * \"buy\"\n  Assets:Stock  2 HOOL {10 USD}\n  Assets:Cash  -20 USD\n\
         2024-01-03 * \"oversell\"\n  Assets:Stock  -5 HOOL {}\n  Assets:Broker  50 USD\n",
    );
    let codes: Vec<&str> = ledger.errors.iter().map(|e| e.code.as_str()).collect();
    assert!(
        codes.contains(&"E1001") && codes.contains(&"PLUGIN_WRITE"),
        "{:?}",
        ledger.errors
    );
    assert!(ledger.errors.iter().any(|error| error.is_booking_failure()));
    assert!(opened(&ledger).is_empty());
}

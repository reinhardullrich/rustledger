//! End-to-end checks for the same loader used by rledger.
use rustledger_core::{
    Directive, Number,
    format::{FormatConfig, format_directives},
};
use rustledger_loader::{Ledger, LoadOptions, VirtualFileSystem, load_with_fs};

fn checked(source: &str) -> Ledger {
    let mut fs = VirtualFileSystem::new();
    fs.add_file("/test.bean", source.to_owned());
    let options = LoadOptions {
        validate: true,
        run_plugins: false,
        collect_capital_gains: true,
        ..LoadOptions::default()
    };
    load_with_fs("/test.bean".as_ref(), &options, Box::new(fs)).unwrap()
}

fn booked(source: &str) -> Ledger {
    let ledger = checked(source);
    assert!(ledger.errors.is_empty(), "{:?}", ledger.errors);
    ledger
}
fn exported(l: &Ledger) -> String {
    format_directives(
        l.directives.iter().map(|d| &d.value),
        &FormatConfig::default(),
    )
}
fn numbers(l: &Ledger) -> Vec<Number> {
    l.directives
        .iter()
        .filter_map(|d| match &d.value {
            Directive::Transaction(t) => Some(t),
            _ => None,
        })
        .flat_map(|t| {
            t.postings
                .iter()
                .map(|p| p.value.amount().unwrap().number.clone())
        })
        .collect()
}
#[test]
fn amounts_survive_booking_and_text_reload() {
    let source = r#"2023-01-01 open Assets:Cash
2023-01-01 open Income:Test
2023-01-02 * "third"
  Assets:Cash (100 / 3) EUR
  Income:Test
2023-01-03 * "wide"
  Assets:Cash 90000000000000000000000000001.25 EUR
  Income:Test
2023-01-04 * "tiny"
  Assets:Cash (0.000000000000000001 * 0.00000000001) EUR
  Income:Test
2023-01-05 * "compact again"
  Assets:Cash ((100 / 3) * 3) EUR
  Income:Test
"#;
    let ledger = booked(source);
    let values = numbers(&ledger);
    assert_eq!(values.len(), 8);
    assert_eq!(values[0].to_string(), "(100 / 3)");
    assert_eq!(values[2].to_string(), "90000000000000000000000000001.25");
    assert_eq!(values[4].to_string(), "0.00000000000000000000000000001");
    assert_eq!(values[6], Number::from(100));
    for pair in values.chunks_exact(2) {
        assert_eq!(pair[0], -&pair[1]);
    }
    let text = exported(&ledger);
    assert_eq!(numbers(&booked(&text)), values, "{text}");
}
#[test]
fn thirds_preserve_cost_and_inferred_gains() {
    let mut source = String::from(
        r#"2020-01-01 open Assets:Stock "FIFO"
2020-01-01 open Assets:Cash
2020-01-01 open Income:Gain
2020-01-02 * "buy"
  Assets:Stock 3 ABC {{100 EUR}}
  Assets:Cash -100 EUR
"#,
    );
    for day in 3..=5 {
        source.push_str(&format!("2020-01-0{day} * \"sell\"\n  Assets:Stock -1 ABC {{}} @ 40 EUR\n  Assets:Cash 40 EUR\n  Income:Gain\n"));
    }
    for _ in 0..2 {
        let ledger = booked(&source);
        assert_eq!(ledger.capital_gains.len(), 3);
        for sale in &ledger.capital_gains {
            assert_eq!(sale.cost_basis.number, Number::from(100) / 3);
            assert_eq!(sale.proceeds.number, Number::from(40));
        }
        let amounts = numbers(&ledger);
        for i in [4, 7, 10] {
            assert_eq!(amounts[i], Number::from(-20) / 3);
        }
        source = exported(&ledger);
        assert!(source.contains("(-20 / 3)"), "{source}");
    }
}

const BROKER: &str = r#"2024-01-01 open Assets:Broker
2024-01-01 open Assets:Cash
2024-01-01 open Expenses:Rounding
2024-01-02 * "Broker statement"
  Assets:Broker  3.00 XYZ {3.333 EUR}
  Assets:Cash  -10.00 EUR
"#;

#[test]
fn unexplained_differences_block_queries_even_with_legacy_options() {
    for settings in [
        "",
        "option \"account_rounding\" \"Rounding\"\n",
        "option \"tolerance_multiplier\" \"100\"\n",
        "option \"inferred_tolerance_default\" \"EUR:1\"\n",
        "option \"infer_tolerance_from_cost\" \"TRUE\"\n",
    ] {
        let ledger = checked(&format!("{settings}{BROKER}"));
        assert!(ledger.blocks_queries());
        assert!(
            ledger
                .errors
                .iter()
                .any(|e| e.code == "E3001" && e.message.contains("-0.001")),
            "{settings} {:?}",
            ledger.errors
        );
        assert_eq!(numbers(&ledger).len(), 2);
    }
    let wrong = checked(&format!("{BROKER}  Expenses:Rounding  0.00099 EUR\n"));
    assert!(wrong.errors.iter().any(|e| e.code == "E3001"));
}

#[test]
fn explicit_rounding_line_keeps_source_amounts_and_survives_reload() {
    let source = format!("{BROKER}  Expenses:Rounding\n");
    let ledger = booked(&source);
    let values = numbers(&ledger);
    assert_eq!(
        values,
        [Number::from(3), Number::from(-10), Number::new(1, 3)]
    );
    let text = exported(&ledger);
    assert!(text.contains("Expenses:Rounding"));
    assert_eq!(numbers(&booked(&text)), values);
    let opposite = booked(&source.replace("3.333 EUR", "3.334 EUR"));
    assert_eq!(numbers(&opposite)[2], Number::new(-2, 3));
    let fractional = booked(&source.replace("3.333 EUR", "(100 / 31) EUR"));
    assert_eq!(numbers(&fractional)[2], Number::from(10) / 31);
    assert_eq!(
        numbers(&booked(&exported(&fractional))),
        numbers(&fractional)
    );
}

#[test]
fn a_rounding_posting_closes_only_its_own_currency() {
    let source = format!(
        "{BROKER}  Assets:Cash  0.00000000000000000000000000001 USD\n  Expenses:Rounding  EUR\n"
    );
    let l = checked(&source);
    assert!(
        l.errors
            .iter()
            .any(|e| e.code == "E3001" && e.message.contains("USD")),
        "{:?}",
        l.errors
    );
    let l = booked(&format!("{source}  Expenses:Rounding  USD\n"));
    let v = numbers(&l);
    assert_eq!(v[3], Number::new(1, 3));
    assert_eq!(v[4], -v[2].clone());
}

#[test]
fn assertions_become_exact_even_with_a_written_allowance() {
    let source =
        format!("{BROKER}  Expenses:Rounding\n2024-01-03 balance Assets:Cash -9.999 ~ 1 EUR\n");
    let l = checked(&source);
    assert!(l.errors.iter().any(|e| e.code == "E2001"));
}

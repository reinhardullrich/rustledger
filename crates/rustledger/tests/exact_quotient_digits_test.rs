//! Check exact quotients and their products in booking, queries and text output.

mod common;

use rustledger_core::{CostNumber, Directive, Transaction};
use rustledger_loader::{Ledger, LoadOptions, load};
use std::io::Write;
use std::path::Path;
use std::process::Command;

/// Whole-number legs throughout, so the tolerance is zero and beancount's
/// rounding shows (it reports the first two as unbalanced).
const LEDGER: &str = r#"2024-01-01 open Assets:Bank
2024-01-01 open Assets:X
2024-01-01 open Assets:Stock
2024-01-01 open Assets:Avg "AVERAGE"
2024-01-01 open Income:Gains

2024-01-02 * "interpolated price"
  Assets:X  3 X @ USD
  Assets:Bank  -10 USD

2024-01-03 * "interpolated cost"
  Assets:Stock  3 Y {USD}
  Assets:Bank  -10 USD

2024-01-04 * "total price"
  Assets:X  3 HOOL @@ 1000.00 USD
  Assets:Bank

2024-01-05 * "total cost"
  Assets:Stock  3 Z {{1000.00 USD}}
  Assets:Bank

2024-01-06 * "compound cost"
  Assets:Stock  17.125 ACME {286.04 # 2.75 USD}
  Assets:Bank

2024-01-07 * "total-cost lot sold whole"
  Assets:Stock  -3 Z {} @ 400.00 USD
  Assets:Bank  1200.00 USD
  Income:Gains

2024-02-01 * "average buy 1"
  Assets:Avg  1 W {10.00 USD}
  Assets:Bank

2024-02-02 * "average buy 2"
  Assets:Avg  2 W {11.00 USD}
  Assets:Bank

2024-02-03 * "average sell"
  Assets:Avg  -1 W {}
  Assets:Bank  12.00 USD
  Income:Gains

2024-02-04 * "average sell rest"
  Assets:Avg  -2 W {}
  Assets:Bank  24.00 USD
  Income:Gains
"#;

/// One booked posting: `(narration, account, units, cost, price, weight)`,
/// each number the full `Number` string. `cost` is the per-unit cost, then
/// ` / total T` when booking keeps the lot's exact total beside it.
type Row = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    &'static str,
);

/// Exact amounts, including the two proportional sales from the average-cost pool.
const BOOKED: &[Row] = &[
    (
        "interpolated price",
        "Assets:X",
        "3",
        None,
        Some("(10 / 3)"),
        "10",
    ),
    (
        "interpolated price",
        "Assets:Bank",
        "-10",
        None,
        None,
        "-10",
    ),
    (
        "interpolated cost",
        "Assets:Stock",
        "3",
        Some("(10 / 3) / total 10"),
        None,
        "10",
    ),
    ("interpolated cost", "Assets:Bank", "-10", None, None, "-10"),
    (
        "total price",
        "Assets:X",
        "3",
        None,
        Some("(1000 / 3)"),
        "1000",
    ),
    (
        "total price",
        "Assets:Bank",
        "-1000.00",
        None,
        None,
        "-1000.00",
    ),
    (
        "total cost",
        "Assets:Stock",
        "3",
        Some("(1000 / 3) / total 1000.00"),
        None,
        "1000.00",
    ),
    (
        "total cost",
        "Assets:Bank",
        "-1000.00",
        None,
        None,
        "-1000.00",
    ),
    (
        "compound cost",
        "Assets:Stock",
        "17.125",
        Some("(980237 / 3425) / total 4901.18500"),
        None,
        "4901.18500",
    ),
    (
        "compound cost",
        "Assets:Bank",
        "-4901.18500",
        None,
        None,
        "-4901.18500",
    ),
    (
        "total-cost lot sold whole",
        "Assets:Stock",
        "-3",
        Some("(1000 / 3)"),
        Some("400.00"),
        "-1000",
    ),
    (
        "total-cost lot sold whole",
        "Assets:Bank",
        "1200.00",
        None,
        None,
        "1200.00",
    ),
    (
        "total-cost lot sold whole",
        "Income:Gains",
        "-200.00",
        None,
        None,
        "-200.00",
    ),
    (
        "average sell",
        "Assets:Avg",
        "-1",
        Some("(32 / 3)"),
        None,
        "(-32 / 3)",
    ),
    (
        "average sell",
        "Income:Gains",
        "(-4 / 3)",
        None,
        None,
        "(-4 / 3)",
    ),
    (
        "average sell rest",
        "Assets:Avg",
        "-2",
        Some("(32 / 3)"),
        None,
        "(-64 / 3)",
    ),
    (
        "average sell rest",
        "Income:Gains",
        "(-8 / 3)",
        None,
        None,
        "(-8 / 3)",
    ),
];

fn write_ledger() -> tempfile::NamedTempFile {
    let mut f = tempfile::Builder::new()
        .prefix("exact-quotient-digits-")
        .suffix(".beancount")
        .tempfile()
        .expect("create tempfile");
    f.write_all(LEDGER.as_bytes()).expect("write ledger");
    f
}

fn transaction<'a>(ledger: &'a Ledger, narration: &str) -> &'a Transaction {
    ledger
        .directives
        .iter()
        .find_map(|d| match &d.value {
            Directive::Transaction(t) if t.narration.as_str() == narration => Some(t),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no transaction {narration:?}"))
}

fn cost_string(number: &CostNumber) -> String {
    match number {
        CostNumber::PerUnit { value } => value.to_string(),
        CostNumber::PerUnitFromTotal(b) => format!("{} / total {}", b.per_unit, b.total),
        CostNumber::Total { .. } | CostNumber::Compound { .. } => {
            panic!("cost left unbooked: {number:?}")
        }
    }
}

/// The booked value of every posting in [`BOOKED`], every digit.
#[test]
fn test_booked_quotients_keep_every_digit() {
    let file = write_ledger();
    let ledger = load(file.path(), &LoadOptions::default()).expect("the ledger loads");
    let errors: Vec<String> = ledger.errors.iter().map(|e| format!("{e:?}")).collect();
    assert!(errors.is_empty(), "{errors:#?}");

    for &(narration, account, units, cost, price, weight) in BOOKED {
        let posting = transaction(&ledger, narration)
            .postings
            .iter()
            .find(|p| p.account.as_str() == account)
            .unwrap_or_else(|| panic!("{narration}: no {account} posting"));
        let got = (
            posting.amount().map(|a| a.number.to_string()),
            posting
                .cost
                .as_deref()
                .and_then(|c| c.number.as_ref())
                .map(cost_string),
            posting
                .price
                .as_deref()
                .and_then(|p| p.amount.as_ref())
                .and_then(|a| a.as_amount())
                .map(|a| a.number.to_string()),
            rustledger_booking::posting_weight(posting).map(|w| w.number.to_string()),
        );
        let want = (
            Some(units.to_string()),
            cost.map(str::to_string),
            price.map(str::to_string),
            Some(weight.to_string()),
        );
        assert_eq!(
            got, want,
            "{narration} / {account}: (units, cost, price, weight)"
        );
    }
}

fn rledger_query(bin: &Path, file: &Path, bql: &str) -> String {
    let out = Command::new(bin)
        .args(["query", "--no-cache", "-f", "csv"])
        .arg(file)
        .arg(bql)
        .output()
        .expect("run rledger query");
    assert!(
        out.status.success(),
        "rledger query failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// What `rledger query` shows of the same postings: `str()` of each column
/// prints the value whole, as the library holds it (the cost column shows
/// only the per-unit cost, never the kept total).
#[test]
fn test_query_prints_every_digit_of_the_quotients() {
    let file = write_ledger();
    let got = rledger_query(
        &common::rledger_binary(),
        file.path(),
        "SELECT narration, account, str(number), str(cost_number), \
         str(number(price)), str(number(weight)) \
         WHERE cost_number IS NOT NULL OR price IS NOT NULL OR narration ~ 'interpolated'",
    );
    assert_eq!(
        got,
        "narration,account,str(number),str(cost_number),str(number(price)),str(number(weight))\n\
         interpolated price,Assets:X,3,,(10 / 3),10\n\
         interpolated price,Assets:Bank,-10,,,-10\n\
         interpolated cost,Assets:Stock,3,(10 / 3),,10\n\
         interpolated cost,Assets:Bank,-10,,,-10\n\
         total price,Assets:X,3,,(1000 / 3),1000\n\
         total cost,Assets:Stock,3,(1000 / 3),,1000.00\n\
         compound cost,Assets:Stock,17.125,(980237 / 3425),,4901.18500\n\
         total-cost lot sold whole,Assets:Stock,-3,(1000 / 3),400.00,-1000\n\
         average buy 1,Assets:Avg,1,10.00,,10.00\n\
         average buy 2,Assets:Avg,2,11.00,,22.00\n\
         average sell,Assets:Avg,-1,(32 / 3),,(-32 / 3)\n\
         average sell rest,Assets:Avg,-2,(32 / 3),,(-64 / 3)\n"
    );
}

/// `PRINT` renders the booked transactions with every digit of the quotients
/// and the elided legs rledger interpolated exactly (beancount books those
/// three legs at `-1000 USD` twice and
/// `-4901.185000000000000000000001 USD`).
#[test]
fn test_print_renders_every_digit_of_the_quotients() {
    let file = write_ledger();
    let got = rledger_query(
        &common::rledger_binary(),
        file.path(),
        "PRINT FROM date >= 2024-01-02 AND date <= 2024-01-06",
    );
    let lines: Vec<&str> = got
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("Assets:"))
        .collect();
    assert_eq!(
        lines,
        [
            "Assets:X       3 X @ (10 / 3) USD",
            "Assets:Bank  -10 USD",
            "Assets:Stock    3 Y {(10 / 3) USD, 2024-01-03}",
            "Assets:Bank   -10 USD",
            "Assets:X            3 HOOL @ (1000 / 3) USD",
            "Assets:Bank  -1000.00 USD",
            "Assets:Stock         3 Z {(1000 / 3) USD, 2024-01-05}",
            "Assets:Bank   -1000.00 USD",
            "Assets:Stock       17.125 ACME {(980237 / 3425) USD, 2024-01-06}",
            "Assets:Bank   -4901.18500 USD",
        ]
    );
}

#[test]
fn query_whole_numbers_fractions_and_exports_share_one_type() {
    let mut f = tempfile::Builder::new().suffix(".bean").tempfile().unwrap();
    f.write_all(
        br#"option "display_precision" "EUR:0.01"
2024-01-01 open Assets:A
2024-01-01 open Equity:B
2024-01-02 * "first"
  sample: 5
  minimum: -9223372036854775808
  Assets:A (1 / 3) EUR
  Equity:B
2024-01-03 * "second"
  sample: 5.0
  minimum: -9223372036854775808
  Assets:A (2 / 3) EUR
  Equity:B
"#,
    )
    .unwrap();
    let bin = common::rledger_binary();
    let query = |sql: &str| rledger_query(&bin, f.path(), sql);
    let arithmetic = query(
        "SELECT 3 * number, number * 3, int(3) * number, 3 * 0.00000000000000000000000000001, abs(entry_meta('minimum')), -entry_meta('minimum'), int(9223372036854775808) WHERE account = 'Assets:A' LIMIT 1",
    );
    assert_eq!(
        arithmetic.lines().nth(1),
        Some(
            "1,1,1,0.00000000000000000000000000003,9223372036854775808,9223372036854775808,9223372036854775808"
        )
    );
    let distinct = query("SELECT DISTINCT entry_meta('sample')");
    assert_eq!(distinct.lines().skip(1).collect::<Vec<_>>(), ["5"]);
    let groups = query("SELECT entry_meta('sample'), count(*) GROUP BY entry_meta('sample')");
    assert_eq!(groups.lines().skip(1).collect::<Vec<_>>(), ["5,4"]);
    let sql = "SELECT number, units(position), position, cost(position), balance WHERE account = 'Assets:A'";
    assert_eq!(
        query(sql).lines().nth(1),
        Some("0.3333333333333333333333333333,0.33 EUR,0.33 EUR,0.33 EUR,0.33 EUR")
    );
    let raw = Command::new(&bin)
        .args(["query", "--no-cache", "-f", "csv", "-m"])
        .arg(f.path())
        .arg(sql)
        .output()
        .unwrap();
    assert!(
        raw.status.success(),
        "{}",
        String::from_utf8_lossy(&raw.stderr)
    );
    assert_eq!(
        String::from_utf8(raw.stdout).unwrap().lines().nth(1),
        Some("0.3333333333333333333333333333,0.33,0.33,0.33,0.33")
    );
}

#[test]
fn spreadsheet_rounding_uses_each_currency_after_aggregation() {
    let mut file = tempfile::Builder::new().suffix(".bean").tempfile().unwrap();
    file.write_all(
        br#"option "display_precision" "EUR:0.01"
option "display_precision" "BTC:0.00000001"
option "display_precision" "JPY:1"
2024-01-01 open Assets:Cash
2024-01-01 open Assets:Stock
2024-01-01 open Equity:Start
2024-01-02 * "stock"
  Assets:Stock (1 / 3) BTC {(10 / 3) EUR}
  Equity:Start
2024-01-03 * "cash"
  Assets:Cash (1 / 3) EUR
  Assets:Cash (1 / 3) EUR
  Assets:Cash (1 / 3) EUR
  Equity:Start
2024-01-04 * "tiny"
  Assets:Cash (1 / 3000) EUR
  Equity:Start
2024-01-05 * "yen"
  Assets:Cash (2 / 3) JPY
  Equity:Start
"#,
    )
    .unwrap();
    let bin = common::rledger_binary();
    let query = |sql: &str| rledger_query(&bin, file.path(), sql);
    let sql = "SELECT position, cost(position) WHERE account = 'Assets:Stock'";
    assert_eq!(
        query(sql).lines().nth(1),
        Some("0.33333333 BTC { 3.33 EUR},1.11 EUR")
    );
    assert_eq!(
        query("SELECT units(position), balance WHERE account = 'Assets:Cash'")
            .lines()
            .nth(3),
        Some("0.33 EUR,1.00 EUR")
    );
    assert_eq!(
        query("SELECT units(position) WHERE account = 'Assets:Cash'")
            .lines()
            .skip(4)
            .collect::<Vec<_>>(),
        ["0.00 EUR", "1 JPY"]
    );
    for fmt in ["json", "beancount"] {
        let out = Command::new(&bin)
            .args(["query", "--no-cache", "-f", fmt])
            .arg(file.path())
            .arg(sql)
            .output()
            .unwrap();
        assert!(out.status.success());
        let exact = String::from_utf8(out.stdout).unwrap();
        for value in ["(1 / 3)", "(10 / 3)", "(10 / 9)"] {
            assert!(exact.contains(value), "{fmt} {exact}");
        }
    }
}

fn query_source(source: &str, format: &str, query: &str) -> String {
    let mut file = tempfile::Builder::new().suffix(".bean").tempfile().unwrap();
    file.write_all(source.as_bytes()).unwrap();
    let out = Command::new(common::rledger_binary())
        .args(["query", "--no-cache", "-f", format])
        .arg(file.path())
        .arg(query)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{query}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

const TWO_LOTS: &str = r#"2020-01-01 open Assets:A "FIFO"
2020-01-01 open Equity:B
2020-01-02 * "first"
  Assets:A  1 X {10 EUR}
  Equity:B
2020-01-03 * "second"
  Assets:A  1 X {50 EUR}
  Equity:B
"#;

#[test]
fn grouping_preserves_cost_and_inventory_and_ignores_written_scale() {
    let money = TWO_LOTS
        .replace("1 X {10 EUR}", "1 EUR")
        .replace("1 X {50 EUR}", "1.00 EUR");
    for from in ["", "FROM #postings"] {
        for (src, key, groups) in [
            (TWO_LOTS, "position", 2),
            (&money, "units(position)", 1),
            (&money, "balance", 2),
        ] {
            let result = query_source(
                src,
                "csv",
                &format!("SELECT {key}, count(*) {from} WHERE account = 'Assets:A' GROUP BY {key}"),
            );
            assert_eq!(result.lines().count(), groups + 1, "{key} {from}: {result}");
            if groups == 1 {
                assert!(result.trim_end().ends_with(",2"), "{result}");
            }
        }
    }
}

#[test]
fn distinct_uses_only_visible_columns_after_ordering() {
    for from in ["", "FROM #postings"] {
        let result = query_source(
            TWO_LOTS,
            "csv",
            &format!("SELECT DISTINCT account {from} WHERE account = 'Assets:A' ORDER BY date"),
        );
        assert_eq!(result.lines().collect::<Vec<_>>(), ["account", "Assets:A"]);
    }
    let many = format!(
        "2020-01-01 open Assets:A\n2020-01-01 open Equity:B\n{}",
        "2020-01-02 * \"repeat\"\n  Assets:A  1 EUR\n  Equity:B\n".repeat(501)
    );
    let result = query_source(
        &many,
        "csv",
        "SELECT DISTINCT account ORDER BY number LIMIT 2",
    );
    assert_eq!(
        result.lines().collect::<Vec<_>>(),
        ["account", "Equity:B", "Assets:A"]
    );
    let lots = TWO_LOTS.replace("50 EUR", "10 EUR");
    let result = query_source(
        &lots,
        "csv",
        "SELECT DISTINCT position WHERE account = 'Assets:A'",
    );
    assert_eq!(result.lines().count(), 3, "{result}");
}

#[test]
fn print_preserves_the_global_average_booking_method() {
    let source = r#"option "booking_method" "AVERAGE"
2020-01-01 open Assets:A
2020-01-01 open Assets:Cash
2020-01-01 open Income:Gain
2020-01-02 * "first"
  Assets:A  3 X {{10 EUR}}
  Assets:Cash
2020-01-03 * "second"
  Assets:A  2 X {7 EUR}
  Assets:Cash
2020-01-04 * "sale"
  Assets:A  -1 X {} @ 11 EUR
  Assets:Cash  11 EUR
  Income:Gain
"#;
    let printed = query_source(source, "beancount", "PRINT");
    assert_eq!(
        printed
            .matches("option \"booking_method\" \"AVERAGE\"")
            .count(),
        1,
        "{printed}"
    );
    let query = "SELECT units(position) WHERE account = 'Income:Gain'";
    let original = query_source(source, "json", query);
    assert!(original.contains("-6.2"), "{original}");
    assert_eq!(query_source(&printed, "json", query), original, "{printed}");
}

#[test]
fn scalar_and_currency_display_can_exceed_28_digits() {
    let large = "79228162514264337593543950335";
    let result = query_source(
        TWO_LOTS,
        "text",
        &format!("SELECT {large} AS amount LIMIT 1"),
    );
    assert!(result.contains(large), "{result}");
    for places in [29, 30] {
        let zeros = "0".repeat(places);
        let source = format!(
            "option \"display_precision\" \"EUR:0.{zeros}\"\n{}",
            TWO_LOTS.replace("1 X {10 EUR}", "1 EUR")
        );
        for format in ["text", "csv"] {
            let result = query_source(
                &source,
                format,
                "SELECT units(position) WHERE account = 'Assets:A' LIMIT 1",
            );
            assert!(result.contains(&format!("1.{zeros} EUR")), "{result}");
        }
    }
}

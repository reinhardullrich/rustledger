//! `rledger report register` and `report journal --running` (#2741): the
//! running-balance column.
//!
//! The running total is the mixed inventory of the postings `--account`
//! matched (every posting when there is no filter), shown after each
//! posting. It is computed over the whole report before `--limit` drops rows
//! from the top, and a windowed report's opening-balance summaries sort
//! first among same-date rows so the totals carry the pre-window balances
//! in from the first row.
//!
//! Each total is shown at the ledger's display precision for its currency,
//! in every format, as bean-query 0.2.0 shows its running `balance` column
//! (text and CSV alike) and Fava its journal.

mod common;

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

const LEDGER: &str = r#"option "operating_currency" "USD"

2024-01-01 open Assets:Bank USD
2024-01-01 open Assets:Euro EUR
2024-01-01 open Expenses:Food USD
2024-01-01 open Income:Salary USD

2024-01-05 * "salary"
  Assets:Bank  1000.00 USD
  Income:Salary

2024-01-06 * "groceries"
  Expenses:Food  50.00 USD
  Assets:Bank

2024-01-07 * "fx"
  Assets:Euro  200.00 EUR @@ 220.00 USD
  Assets:Bank  -220.00 USD

2024-01-08 * "lunch"
  Expenses:Food  12.50 USD
  Assets:Bank
"#;

fn write_fixture(source: &str) -> tempfile::NamedTempFile {
    let mut f = tempfile::Builder::new()
        .prefix("report-register-")
        .suffix(".beancount")
        .tempfile()
        .expect("create tempfile");
    f.write_all(source.as_bytes()).expect("write fixture");
    f
}

fn run_raw(binary: &PathBuf, args: &[&str]) -> std::process::Output {
    Command::new(binary)
        .args(args)
        .args((args[0] == "report").then_some("--no-pager"))
        .output()
        .unwrap_or_else(|e| panic!("run rledger {args:?}: {e}"))
}

fn run(binary: &PathBuf, args: &[&str]) -> String {
    let out = run_raw(binary, args);
    assert!(
        out.status.success(),
        "rledger {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn json(binary: &PathBuf, args: &[&str]) -> Value {
    let stdout = run(binary, args);
    serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {stdout}"))
}

/// `(account, running_total)` for every posting row, in order.
fn running_rows(v: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for txn in v.as_array().expect("journal is an array") {
        for p in txn["postings"].as_array().expect("postings array") {
            out.push((
                p["account"].as_str().expect("account").to_string(),
                p["running_total"]
                    .as_str()
                    .expect("running_total field")
                    .to_string(),
            ));
        }
    }
    out
}

fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(a, r)| (a.to_string(), r.to_string()))
        .collect()
}

#[test]
fn register_is_the_journal_plus_the_running_column() {
    let bin = common::rledger_binary();
    let f = write_fixture(LEDGER);
    let path = f.path().to_str().unwrap();

    // No payee in this ledger, so the description lines never contain the
    // payee/narration separator and a `|` can only be the column's.
    let journal = run(&bin, &["report", path, "journal"]);
    assert!(journal.starts_with("Transaction Journal"), "{journal}");
    assert!(
        !journal.contains(" | "),
        "plain journal must stay columnless: {journal}"
    );

    let register = run(&bin, &["report", path, "register"]);
    assert!(register.starts_with("Transaction Register"), "{register}");
    assert!(
        register.contains(" | 1000.00 USD"),
        "register must carry the running column: {register}"
    );
    // The exact rendered line pins the columns (#2741): account padded to
    // 50, the number right-aligned in 12, the currency left-aligned in the
    // widest one shown (3 here), then the total after `| `.
    assert!(
        register.contains(
            "  Assets:Bank                                             -220.00 USD | 200.00 EUR, -220.00 USD"
        ),
        "{register}"
    );
    // An empty total leaves the bare `|` last, and no posting line ends in
    // the whitespace `trim_end` is there to eat.
    let posting_lines: Vec<&str> = register.lines().filter(|l| l.starts_with("  ")).collect();
    assert!(
        posting_lines.iter().any(|l| l.ends_with('|')),
        "a zero running total must leave the bare `|` last: {register}"
    );
    assert!(
        posting_lines.iter().all(|l| *l == l.trim_end()),
        "no posting line may end in whitespace: {register:?}"
    );

    let journal_running = run(&bin, &["report", path, "journal", "--running"]);
    assert!(
        journal_running.starts_with("Transaction Journal"),
        "{journal_running}"
    );
    assert!(
        journal_running.contains(" | 1000.00 USD"),
        "journal --running must carry the running column: {journal_running}"
    );
}

#[test]
fn running_total_is_the_mixed_inventory_of_every_posting_shown() {
    let bin = common::rledger_binary();
    let f = write_fixture(LEDGER);
    let path = f.path().to_str().unwrap();

    let v = json(&bin, &["report", path, "-f", "json", "register"]);
    // Unfiltered, every posting moves the total — so a balanced ledger's
    // column zigzags back to zero like hledger's, and stays non-zero only
    // where a cost/price conversion changed the currency mix (the fx row).
    assert_eq!(
        running_rows(&v),
        rows(&[
            ("Assets:Bank", "1000.00 USD"),
            ("Income:Salary", ""),
            ("Expenses:Food", "50.00 USD"),
            ("Assets:Bank", ""),
            ("Assets:Euro", "200.00 EUR"),
            ("Assets:Bank", "200.00 EUR, -220.00 USD"),
            ("Expenses:Food", "200.00 EUR, -207.50 USD"),
            ("Assets:Bank", "200.00 EUR, -220.00 USD"),
        ])
    );
}

#[test]
fn running_total_counts_only_the_postings_the_account_filter_matched() {
    let bin = common::rledger_binary();
    let f = write_fixture(LEDGER);
    let path = f.path().to_str().unwrap();

    // The journal filter keeps whole transactions, so both legs of each are
    // shown — but only the matched legs move the total, which is what makes
    // `--account Assets:Bank` read as the bank balance over time.
    let v = json(
        &bin,
        &[
            "report",
            path,
            "-f",
            "json",
            "register",
            "--account",
            "Assets:Bank",
        ],
    );
    assert_eq!(
        running_rows(&v),
        rows(&[
            ("Assets:Bank", "1000.00 USD"),
            ("Income:Salary", "1000.00 USD"),
            ("Expenses:Food", "1000.00 USD"),
            ("Assets:Bank", "950.00 USD"),
            ("Assets:Euro", "950.00 USD"),
            ("Assets:Bank", "730.00 USD"),
            ("Expenses:Food", "730.00 USD"),
            ("Assets:Bank", "717.50 USD"),
        ])
    );
}

#[test]
fn the_total_as_of_each_row_survives_limit_dropping_rows() {
    let bin = common::rledger_binary();
    let f = write_fixture(LEDGER);
    let path = f.path().to_str().unwrap();

    // `--limit` drops rows from the top: the two rows it keeps are fx and
    // lunch, and their totals still carry salary and groceries.
    let v = json(
        &bin,
        &["report", path, "-f", "json", "register", "--limit", "2"],
    );
    assert_eq!(
        running_rows(&v),
        rows(&[
            ("Assets:Euro", "200.00 EUR"),
            ("Assets:Bank", "200.00 EUR, -220.00 USD"),
            ("Expenses:Food", "200.00 EUR, -207.50 USD"),
            ("Assets:Bank", "200.00 EUR, -220.00 USD"),
        ])
    );
}

#[test]
fn windowed_register_carries_the_opening_balances_in() {
    let bin = common::rledger_binary();
    let f = write_fixture(LEDGER);
    let path = f.path().to_str().unwrap();

    // The window starts on fx's own date, which is where an opening-balance
    // summary and a real transaction collide: the summary sorts first (it IS
    // the pre-window history), so even the first row's total is the bank's
    // carried-in 950.00 USD and not zero.
    let v = json(
        &bin,
        &[
            "report",
            path,
            "-f",
            "json",
            "register",
            "--from",
            "2024-01-07",
            "--account",
            "Assets:Bank",
        ],
    );
    let txns = v.as_array().expect("journal is an array");
    assert_eq!(txns[0]["flag"], "S", "{v}");
    assert_eq!(txns[0]["narration"], "Opening balance", "{v}");
    assert_eq!(
        running_rows(&v),
        rows(&[
            ("Assets:Bank", "950.00 USD"),
            ("Equity:Opening-Balances", "950.00 USD"),
            ("Assets:Euro", "950.00 USD"),
            ("Assets:Bank", "730.00 USD"),
            ("Expenses:Food", "730.00 USD"),
            ("Assets:Bank", "717.50 USD"),
        ])
    );
}

#[test]
fn csv_carries_the_running_total_column_and_quotes_it() {
    let bin = common::rledger_binary();
    let f = write_fixture(LEDGER);
    let path = f.path().to_str().unwrap();

    let csv = run(&bin, &["report", path, "-f", "csv", "register"]);
    assert_eq!(
        csv.lines().next(),
        Some("date,flag,payee,narration,account,amount,currency,running_total"),
        "{csv}"
    );
    // The mixed total contains a comma, so the field must be escaped.
    assert!(
        csv.contains(",\"200.00 EUR, -220.00 USD\""),
        "the running total must be CSV-escaped: {csv}"
    );

    let plain = run(&bin, &["report", path, "-f", "csv", "journal"]);
    assert_eq!(
        plain.lines().next(),
        Some("date,flag,payee,narration,account,amount,currency"),
        "{plain}"
    );
}

#[test]
fn json_running_total_only_when_asked_for() {
    let bin = common::rledger_binary();
    let f = write_fixture(LEDGER);
    let path = f.path().to_str().unwrap();

    let v = json(&bin, &["report", path, "-f", "json", "journal"]);
    for txn in v.as_array().expect("journal is an array") {
        for p in txn["postings"].as_array().expect("postings array") {
            assert!(
                p.get("running_total").is_none(),
                "plain journal must stay columnless: {v}"
            );
        }
    }
}

/// Three currencies, one of which (`CHF`, the widest) moves only in the first
/// transaction and `EUR` returns to zero and comes back: the shape that pins
/// the running column's per-currency rendering (each currency is rendered
/// when it moves and reused while it does not).
const MIXED: &str = r#"
2024-01-01 open Assets:Bank
2024-01-01 open Assets:Euro
2024-01-01 open Assets:Franc
2024-01-01 open Equity:Opening

2024-01-02 * "open"
  Assets:Franc   5.5 CHF
  Equity:Opening  -5.5 CHF

2024-01-03 * "Shop" "euros in"
  Assets:Euro   10.00 EUR @@ 11.00 USD
  Assets:Bank  -11.00 USD

2024-01-04 * "euros out"
  Assets:Euro  -10.00 EUR @@ 11.00 USD
  Assets:Bank   11.00 USD

2024-01-05 * "euros back"
  Assets:Euro    2.50 EUR @@ 3.00 USD
  Assets:Bank   -3.00 USD
"#;

#[test]
fn register_text_is_exact_for_a_mixed_currency_ledger() {
    let bin = common::rledger_binary();
    let f = write_fixture(MIXED);
    let path = f.path().to_str().unwrap();

    let register = run(&bin, &["report", path, "register"]);
    let expected = "\
Transaction Register
================================================================================

2024-01-02 * open
  Assets:Franc                                                5.5 CHF | 5.5 CHF
  Equity:Opening                                             -5.5 CHF |

2024-01-03 * Shop | euros in
  Assets:Euro                                               10.00 EUR | 10.00 EUR
  Assets:Bank                                              -11.00 USD | 10.00 EUR, -11.00 USD

2024-01-04 * euros out
  Assets:Euro                                              -10.00 EUR | -11.00 USD
  Assets:Bank                                               11.00 USD |

2024-01-05 * euros back
  Assets:Euro                                                2.50 EUR | 2.50 EUR
  Assets:Bank                                               -3.00 USD | 2.50 EUR, -3.00 USD

";
    assert_eq!(register, expected);
}

#[test]
fn a_currency_that_moved_only_in_rows_limit_dropped_still_shows_its_total() {
    let bin = common::rledger_binary();
    let f = write_fixture(MIXED);
    let path = f.path().to_str().unwrap();

    // `--account Assets` keeps CHF's only move (the dropped first row) in the
    // total; the rows shown move EUR and USD alone, so CHF's figure is the
    // one the hidden row left.
    let v = json(
        &bin,
        &[
            "report",
            path,
            "-f",
            "json",
            "register",
            "--account",
            "Assets",
            "--limit",
            "2",
        ],
    );
    assert_eq!(
        running_rows(&v),
        rows(&[
            ("Assets:Euro", "5.5 CHF, -11.00 USD"),
            ("Assets:Bank", "5.5 CHF"),
            ("Assets:Euro", "5.5 CHF, 2.50 EUR"),
            ("Assets:Bank", "5.5 CHF, 2.50 EUR, -3.00 USD"),
        ])
    );
}

#[test]
fn wide_running_total_in_all_formats() {
    let bin = common::rledger_binary();
    let f = write_fixture(
        "2024-01-01 open Assets:A\n\
         2024-01-01 open Assets:B\n\
         2024-01-01 open Equity:E1\n\
         2024-01-01 open Equity:E2\n\
         2024-01-15 * \"small\"\n\
        \x20 Assets:A    1 USD\n\
        \x20 Equity:E1  -1 USD\n\
         2024-02-01 * \"two big asset legs\"\n\
        \x20 Assets:A    40000000000000000000000000000 USD\n\
        \x20 Assets:B    40000000000000000000000000000 USD\n\
        \x20 Equity:E1  -40000000000000000000000000000 USD\n\
        \x20 Equity:E2  -40000000000000000000000000000 USD\n",
    );
    let path = f.path().to_str().unwrap();
    for args in [
        &["report", path, "register"][..],
        &["report", path, "-f", "csv", "register"][..],
        &["report", path, "-f", "json", "register"][..],
    ] {
        let out = run(&bin, args);
        assert!(
            out.contains("80000000000000000000000000000 USD"),
            "{args:?}: {out}"
        );
    }
}

/// #3237: three-way `split_expenses` shares, written to 26-27 places. From
/// the second transaction the total needs 30 significant digits, more than a
/// `Decimal` holds, though it is nowhere near the range.
const SPLIT: &str = r#"2015-01-01 open Income:Pay
2015-01-01 open Expenses:A
2015-01-01 open Expenses:B
2015-01-01 open Expenses:C
2015-01-01 open Assets:Rounding

2015-01-02 * "Split three ways"
  Income:Pay    -38.59 USD
  Expenses:A     12.863333333333333333333333333 USD
  Expenses:B     12.863333333333333333333333333 USD
  Expenses:C     12.863333333333333333333333333 USD
  Assets:Rounding

2015-01-03 * "Split three ways"
  Income:Pay   -900.31 USD
  Expenses:A    300.10333333333333333333333333 USD
  Expenses:B    300.10333333333333333333333333 USD
  Expenses:C    300.10333333333333333333333333 USD
  Assets:Rounding
"#;

/// Every displayed USD value uses 27 places, including numbers too wide
/// to hold their trailing zeros in the compact representation.
#[test]
fn a_running_total_needing_more_digits_than_a_decimal_is_shown_exactly() {
    let bin = common::rledger_binary();
    let f = write_fixture(SPLIT);
    let path = f.path().to_str().unwrap();

    let register = run(&bin, &["report", path, "register"]);
    let expected = "\
Transaction Register
================================================================================

2015-01-02 * Split three ways
  Income:Pay                                         -38.590000000000000000000000000 USD | -38.590000000000000000000000000 USD
  Expenses:A                                         12.863333333333333333333333333 USD | -25.726666666666666666666666667 USD
  Expenses:B                                         12.863333333333333333333333333 USD | -12.863333333333333333333333334 USD
  Expenses:C                                         12.863333333333333333333333333 USD | -0.000000000000000000000000001 USD
  Assets:Rounding                                    0.000000000000000000000000001 USD |

2015-01-03 * Split three ways
  Income:Pay                                         -900.310000000000000000000000000 USD | -900.310000000000000000000000000 USD
  Expenses:A                                         300.103333333333333333333333330 USD | -600.206666666666666666666666670 USD
  Expenses:B                                         300.103333333333333333333333330 USD | -300.103333333333333333333333340 USD
  Expenses:C                                         300.103333333333333333333333330 USD | -0.000000000000000000000000010 USD
  Assets:Rounding                                    0.000000000000000000000000010 USD |

";
    assert_eq!(register, expected);

    // `journal --running` is the same report under its other title.
    let journal = run(&bin, &["report", path, "journal", "--running"]);
    assert_eq!(
        journal,
        expected.replace("Transaction Register", "Transaction Journal")
    );

    let csv = run(&bin, &["report", path, "-f", "csv", "register"]);
    assert!(
        csv.contains(
            "2015-01-03,*,,Split three ways,Expenses:A,300.103333333333333333333333330,USD,\
             -600.206666666666666666666666670 USD\n"
        ),
        "{csv}"
    );

    // Filtered, every posting of a matching transaction is a row and only
    // `Expenses:A` moves the total: `12.863...333 + 300.103...33` needs 30
    // digits too.
    let v = json(
        &bin,
        &["report", path, "-f", "json", "register", "-a", "Expenses:A"],
    );
    assert_eq!(
        running_rows(&v),
        rows(&[
            ("Income:Pay", ""),
            ("Expenses:A", "12.863333333333333333333333333 USD"),
            ("Expenses:B", "12.863333333333333333333333333 USD"),
            ("Expenses:C", "12.863333333333333333333333333 USD"),
            ("Assets:Rounding", "12.863333333333333333333333333 USD"),
            ("Income:Pay", "12.863333333333333333333333333 USD"),
            ("Expenses:A", "312.966666666666666666666666663 USD"),
            ("Expenses:B", "312.966666666666666666666666663 USD"),
            ("Expenses:C", "312.966666666666666666666666663 USD"),
            ("Assets:Rounding", "312.966666666666666666666666663 USD"),
        ])
    );
}

/// The same ledger under `option "display_precision" "USD:0.01"`: every
/// total, the exact ones too, is rounded once to two places. bean-query
/// 0.2.0 shows this column, `-0.00 USD` rows included, identically.
#[test]
fn display_precision_option_rounds_every_running_total() {
    let bin = common::rledger_binary();
    let f = write_fixture(&format!(
        "option \"display_precision\" \"USD:0.01\"\n{SPLIT}"
    ));
    let path = f.path().to_str().unwrap();
    let want = [
        ("Income:Pay", "-38.59 USD"),
        ("Expenses:A", "-25.73 USD"),
        ("Expenses:B", "-12.86 USD"),
        ("Expenses:C", "-0.00 USD"),
        ("Assets:Rounding", ""),
        ("Income:Pay", "-900.31 USD"),
        ("Expenses:A", "-600.21 USD"),
        ("Expenses:B", "-300.10 USD"),
        ("Expenses:C", "-0.00 USD"),
        ("Assets:Rounding", ""),
    ];
    assert_eq!(all_formats(&bin, path), rows(&want));
    let exact = running_rows(&json(&bin, &["report", path, "-f", "json", "register"]));
    assert_eq!(exact[1].1, "-25.726666666666666666666666667 USD");
    assert_eq!(exact[3].1, "-0.000000000000000000000000001 USD");
}

/// `(account, running_total)` of every row of `register`, after checking
/// that CSV and text agree and JSON retains the same accounts.
fn all_formats(bin: &PathBuf, path: &str) -> Vec<(String, String)> {
    let from_json = running_rows(&json(bin, &["report", path, "-f", "json", "register"]));
    let csv = run(bin, &["report", path, "-f", "csv", "register"]);
    // No field before the total holds a comma in these fixtures, so the
    // first seven split plainly; the total is the rest, quoted when mixed.
    let from_csv: Vec<(String, String)> = csv
        .lines()
        .skip(1)
        .map(|line| {
            let fields: Vec<&str> = line.splitn(8, ',').collect();
            (
                fields[4].to_string(),
                fields[7].trim_matches('"').to_string(),
            )
        })
        .collect();
    assert!(
        from_csv
            .iter()
            .map(|r| &r.0)
            .eq(from_json.iter().map(|r| &r.0))
    );
    let text = run(bin, &["report", path, "register"]);
    let from_text: Vec<(String, String)> = text
        .lines()
        .filter(|l| l.starts_with("  "))
        .map(|l| {
            let (head, total) = l.rsplit_once(" |").expect("a posting row");
            let account = head.split_whitespace().next().expect("account");
            (account.to_string(), total.trim().to_string())
        })
        .collect();
    assert_eq!(from_text, from_csv, "text and CSV columns differ");
    let journal = run(bin, &["report", path, "journal", "--running"]);
    assert_eq!(
        journal,
        text.replace("Transaction Register", "Transaction Journal")
    );
    from_csv
}

/// duxbury2015-style: a 2-place ledger whose `split_expenses` shares are
/// thirds. The running column shows `5.33 USD`, not
/// `5.3333333333333333333333333334 USD`, and the `1E-28` residue the three
/// shares leave against the 8.00 paid shows as `0.00 USD` (a negative one as
/// `-0.00 USD`), as bean-query shows a residue. An exactly zero total is
/// still dropped.
#[test]
fn a_two_place_ledger_shows_thirds_and_residues_at_two_places() {
    let bin = common::rledger_binary();
    let f = write_fixture(
        r#"2015-01-01 open Assets:Cash
2015-01-01 open Expenses:Tolls:A
2015-01-01 open Expenses:Tolls:B
2015-01-01 open Expenses:Tolls:C
2015-01-01 open Income:Pay
2015-01-01 open Assets:Rounding

2015-01-02 * "pay"
  Assets:Cash   100.00 USD
  Income:Pay   -100.00 USD

2015-01-02 * "pay"
  Assets:Cash   100.00 USD
  Income:Pay   -100.00 USD

2015-01-02 * "pay"
  Assets:Cash   100.00 USD
  Income:Pay   -100.00 USD

2015-01-03 * "toll split three ways"
  Expenses:Tolls:A   2.6666666666666666666666666667 USD
  Expenses:Tolls:B   2.6666666666666666666666666667 USD
  Expenses:Tolls:C   2.6666666666666666666666666667 USD
  Assets:Cash       -8.00 USD
  Assets:Rounding

2015-01-04 * "refund split three ways"
  Expenses:Tolls:A  -2.6666666666666666666666666667 USD
  Expenses:Tolls:B  -2.6666666666666666666666666667 USD
  Expenses:Tolls:C  -2.6666666666666666666666666667 USD
  Assets:Cash        8.00 USD
  Assets:Rounding

2015-01-05 * "museum"
  Expenses:Tolls:A   5.3333333333333333333333333333 USD
  Assets:Cash       -5.33 USD
  Assets:Rounding
"#,
    );
    let path = f.path().to_str().unwrap();
    let want = [
        ("Assets:Cash", "100.00 USD"),
        ("Income:Pay", ""),
        ("Assets:Cash", "100.00 USD"),
        ("Income:Pay", ""),
        ("Assets:Cash", "100.00 USD"),
        ("Income:Pay", ""),
        ("Expenses:Tolls:A", "2.67 USD"),
        ("Expenses:Tolls:B", "5.33 USD"),
        // 8.0000000000000000000000000001, summed exactly.
        ("Expenses:Tolls:C", "8.00 USD"),
        // The 1E-28 residue.
        ("Assets:Cash", "0.00 USD"),
        ("Assets:Rounding", ""),
        ("Expenses:Tolls:A", "-2.67 USD"),
        ("Expenses:Tolls:B", "-5.33 USD"),
        ("Expenses:Tolls:C", "-8.00 USD"),
        // Back to exactly zero: dropped.
        ("Assets:Cash", "-0.00 USD"),
        ("Assets:Rounding", ""),
        ("Expenses:Tolls:A", "5.33 USD"),
        // 0.0033333333333333333333333333
        ("Assets:Cash", "0.00 USD"),
        ("Assets:Rounding", ""),
    ];
    assert_eq!(all_formats(&bin, path), rows(&want));

    // A negative residue keeps its sign.
    let f = write_fixture(
        r#"2015-01-01 open Assets:Cash
2015-01-01 open Income:Pay

2015-01-02 * "pay"
  Assets:Cash   100.00 USD
  Income:Pay   -100.00 USD

2015-01-02 * "pay"
  Assets:Cash   100.00 USD
  Income:Pay   -100.00 USD

2015-01-03 * "a residue"
  Assets:Cash  -0.0000000000000000000000000001 USD
  Income:Pay    0.0000000000000000000000000001 USD
"#,
    );
    let path = f.path().to_str().unwrap();
    let want = [
        ("Assets:Cash", "100.00 USD"),
        ("Income:Pay", ""),
        ("Assets:Cash", "100.00 USD"),
        ("Income:Pay", ""),
        ("Assets:Cash", "-0.00 USD"),
        ("Income:Pay", ""),
    ];
    assert_eq!(all_formats(&bin, path), rows(&want));
}

/// Each currency at its own precision (the most common number of places in
/// the ledger: USD 2, EUR 4, JPY 0), rounded half-even as Python's default
/// context rounds: bean-query 0.2.0 shows a `0.125 USD` balance as
/// `0.12 USD` and `-0.115 USD` as `-0.12 USD`.
#[test]
fn each_currency_is_shown_at_its_own_precision_half_even() {
    let bin = common::rledger_binary();
    let f = write_fixture(
        r#"2015-01-01 open Assets:Cash
2015-01-01 open Assets:Fx
2015-01-01 open Assets:Yen
2015-01-01 open Income:Pay

2015-01-02 * "usd"
  Assets:Cash   10.00 USD
  Income:Pay   -10.00 USD

2015-01-02 * "usd"
  Assets:Cash   10.00 USD
  Income:Pay   -10.00 USD

2015-01-02 * "eur"
  Assets:Fx     1.2345 EUR
  Income:Pay   -1.2345 EUR

2015-01-02 * "eur"
  Assets:Fx     1.2345 EUR
  Income:Pay   -1.2345 EUR

2015-01-02 * "jpy"
  Assets:Yen    100 JPY
  Income:Pay   -100 JPY

2015-01-03 * "halves"
  Assets:Cash  0.125 USD
  Income:Pay  -0.24 USD
  Assets:Fx   0.00005 EUR
  Assets:Yen   0.5 JPY
  Assets:Yen   1 JPY
  Income:Pay  -1.5 JPY
  Income:Pay  -0.00005 EUR
  Income:Pay   0.115 USD
"#,
    );
    let path = f.path().to_str().unwrap();
    let want = [
        ("Assets:Cash", "10.00 USD"),
        ("Income:Pay", ""),
        ("Assets:Cash", "10.00 USD"),
        ("Income:Pay", ""),
        ("Assets:Fx", "1.2345 EUR"),
        ("Income:Pay", ""),
        ("Assets:Fx", "1.2345 EUR"),
        ("Income:Pay", ""),
        ("Assets:Yen", "100 JPY"),
        ("Income:Pay", ""),
        // 0.125 USD: half to even.
        ("Assets:Cash", "0.12 USD"),
        // -0.115 USD: half to even.
        ("Income:Pay", "-0.12 USD"),
        // 0.00005 EUR, at four places: half to even.
        ("Assets:Fx", "0.0000 EUR, -0.12 USD"),
        // 0.5 JPY, at none: half to even.
        ("Assets:Yen", "0.0000 EUR, 0 JPY, -0.12 USD"),
        // 1.5 JPY: half to even.
        ("Assets:Yen", "0.0000 EUR, 2 JPY, -0.12 USD"),
        ("Income:Pay", "0.0000 EUR, -0.12 USD"),
        ("Income:Pay", "-0.12 USD"),
        ("Income:Pay", ""),
    ];
    assert_eq!(all_formats(&bin, path), rows(&want));
}

#[test]
fn wide_running_total_preserves_every_fractional_digit() {
    let bin = common::rledger_binary();
    // `--account Expenses` sums the shares to `938.899...989 USD`, 30
    // digits, then adds 7.9e28, still in range.
    let big = format!(
        "{SPLIT}\n\
         2015-01-01 open Expenses:Z\n\
         2015-01-01 open Equity:E\n\
         2015-02-01 * \"big\"\n\
        \x20 Expenses:Z   79228162514264337593543000000 USD\n\
        \x20 Equity:E    -79228162514264337593543000000 USD\n"
    );
    let f = write_fixture(&big);
    let path = f.path().to_str().unwrap();
    let register = run(&bin, &["report", path, "register", "-a", "Expenses"]);
    assert!(
        register.contains("| 79228162514264337593543000938.899999999999999999999999989 USD\n"),
        "{register}"
    );
    let wider = format!(
        "{big}\n\
         2015-02-02 * \"bigger\"\n\
        \x20 Expenses:Z   1000000 USD\n\
        \x20 Equity:E    -1000000 USD\n"
    );
    // Whole dollars are now the most frequent precision. This is display only.
    let f = write_fixture(&wider);
    let path = f.path().to_str().unwrap();
    let register = run(&bin, &["report", path, "register", "-a", "Expenses"]);
    assert!(
        register.contains("| 79228162514264337593544000939 USD\n"),
        "{register}"
    );
    let sum = json(
        &bin,
        &[
            "query",
            "-f",
            "json",
            path,
            r#"SELECT sum(number) WHERE account ~ "^Expenses:""#,
        ],
    );
    assert_eq!(
        sum["rows"][0][0],
        "79228162514264337593544000938.899999999999999999999999989"
    );
    // Add a zero-net pair so the same ledger displays 27 fractional places.
    let f = write_fixture(&format!(
        "{wider}\n\
         2015-02-03 * \"offsetting entries\"\n\
        \x20 Expenses:Z    1.000000000000000000000000001 USD\n\
        \x20 Expenses:Z   -1.000000000000000000000000001 USD\n"
    ));
    let path = f.path().to_str().unwrap();
    for args in [
        &["report", path, "register", "-a", "Expenses"][..],
        &["report", path, "-f", "csv", "register", "-a", "Expenses"][..],
        &[
            "report",
            path,
            "-f",
            "json",
            "journal",
            "--running",
            "-a",
            "Expenses",
        ][..],
    ] {
        let out = run(&bin, args);
        assert!(
            out.contains("79228162514264337593544000938.899999999999999999999999989 USD"),
            "{args:?}: {out}"
        );
    }
}

/// A window that opens on two lots bought at a total cost (#3237, with
/// #3236's opening summary): each lot's contra leg weighs its cost amount
/// (`3 X {{100 USD}}` weighs `99.99999999999999999999999999 USD`), and their
/// running sum needs more digits than a `Number` holds. The windowed
/// register is shown, not refused.
#[test]
fn a_windowed_register_over_lots_at_a_total_cost_is_shown() {
    let bin = common::rledger_binary();
    let f = write_fixture(
        r#"2020-01-01 open Assets:Broker
2020-01-01 open Assets:Cash USD

2020-01-02 * "Buy X"
  Assets:Broker  3 X {{100 USD}}
  Assets:Cash  -100 USD

2020-01-03 * "Buy Y"
  Assets:Broker  7 Y {{1000 USD}}
  Assets:Cash  -1000 USD

2020-01-04 * "Buy Z"
  Assets:Broker  6 Z {{10 USD}}
  Assets:Cash  -10 USD

2020-03-01 * "after"
  Assets:Cash     1 USD
  Assets:Broker  -1 USD
"#,
    );
    let path = f.path().to_str().unwrap();
    for format in ["text", "csv", "json"] {
        for report in [&["register"][..], &["journal", "--running"][..]] {
            let mut args = vec!["report", path, "-f", format];
            args.extend_from_slice(report);
            args.extend_from_slice(&["--from", "2020-02-01"]);
            let out = run_raw(&bin, &args);
            assert!(
                out.status.success() && !out.stdout.is_empty(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[test]
fn reports_refuse_failed_balance_assertions_with_or_without_tolerance() {
    let bin = common::rledger_binary();
    let within = write_fixture(&format!(
        "{LEDGER}\n2024-01-09 balance Assets:Bank  717.50 USD\n"
    ));
    assert!(
        run_raw(
            &bin,
            &["report", within.path().to_str().unwrap(), "balances"]
        )
        .status
        .success()
    );
    for (assertion, code) in [("717.52", "E2001"), ("717.51 ~ 0", "E2001")] {
        let f = write_fixture(&format!(
            "{LEDGER}\n2024-01-09 balance Assets:Bank  {assertion} USD\n"
        ));
        for report in ["register", "balances", "holdings", "capgains"] {
            let output = run_raw(
                &bin,
                &["report", f.path().to_str().unwrap(), "-f", "json", report],
            );
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(code),
                "{output:?}"
            );
        }
    }
}

#[test]
fn cancellation_preserves_small_units_in_checks_reports_and_queries() {
    let bin = common::rledger_binary();
    for (large, small) in [
        ("10000000000000000000000000000", "0.01"),
        ("1000", "0.0000000000000000000000000001"),
    ] {
        let prefix = format!(
            r#"2024-01-01 open Assets:Bank EUR
2024-01-01 open Equity:Open EUR
2024-01-02 * "large"
  Assets:Bank  {large} EUR
  Equity:Open  -{large} EUR
2024-01-03 * "small"
  Assets:Bank  {small} EUR
  Equity:Open  -{small} EUR
"#
        );
        let middle = write_fixture(&format!(
            "{prefix}2024-01-04 balance Assets:Bank  {large} ~ 0 EUR\n"
        ));
        let failed = run_raw(&bin, &["check", middle.path().to_str().unwrap()]);
        assert!(!failed.status.success());
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("E2001")
                || String::from_utf8_lossy(&failed.stdout).contains("E2001"),
            "{failed:?}"
        );
        let body = format!(
            "{prefix}2024-01-04 * \"reverse\"\n  Assets:Bank  -{large} EUR\n  Equity:Open  {large} EUR\n"
        );
        let bad = write_fixture(&format!(
            "{body}2024-01-05 balance Assets:Bank  0 ~ 0 EUR\n"
        ));
        let failed = run_raw(&bin, &["check", bad.path().to_str().unwrap()]);
        assert!(!failed.status.success());
        assert!(
            String::from_utf8_lossy(&failed.stderr).contains("E2001")
                || String::from_utf8_lossy(&failed.stdout).contains("E2001"),
            "{failed:?}"
        );
        let f = write_fixture(&format!(
            "{body}2024-01-05 balance Assets:Bank  {small} ~ 0 EUR\n"
        ));
        let path = f.path().to_str().unwrap();
        run(&bin, &["check", path]);
        for (report, field) in [("balances", "amount"), ("holdings", "units")] {
            let rows = json(&bin, &["report", "-f", "json", path, report]);
            let mut bank = rows
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["account"] == "Assets:Bank");
            assert_eq!(bank.next().unwrap()[field], small);
            assert!(bank.next().is_none());
        }
        for expr in ["sum(number)", "sum(position)", "number(sum(position))"] {
            let query = format!("SELECT {expr} WHERE account = 'Assets:Bank'");
            let out = json(&bin, &["query", "-f", "json", path, &query]);
            let cell = &out["rows"][0][0];
            if expr == "sum(position)" {
                assert_eq!(cell["positions"][0]["units"]["number"], small);
                let csv = run(&bin, &["query", "-f", "csv", path, &query]);
                assert_eq!(csv.lines().nth(1), Some("0 EUR"));
                let text = run(&bin, &["query", "-f", "text", path, &query]);
                assert!(text.contains(small), "{text}");
            } else {
                assert_eq!(cell, small);
            }
        }
    }
}

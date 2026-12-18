//! Independent portfolio examples through the actual loader, booking and CLI.
use serde_json::Value;
use std::process::Command;

fn execute(src: &str, opts: &[&str], format: &str, success: bool) -> std::process::Output {
    execute_currency(src, opts, format, success, "EUR")
}
fn execute_currency(
    src: &str,
    opts: &[&str],
    format: &str,
    success: bool,
    currency: &str,
) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("portfolio.bean");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rledger"))
        .env("BEANCOUNT_DISABLE_LOAD_CACHE", "1")
        .env("RLEDGER_CONFIG_DIR", dir.path())
        .arg("report")
        .arg(&path)
        .args(["--format", format, "returns", "--currency", currency])
        .args(opts)
        .output()
        .unwrap();
    assert_eq!(
        out.status.success(),
        success,
        "{opts:?} {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), src);
    out
}

fn run(src: &str, opts: &[&str], format: &str, success: bool) -> String {
    let out = execute(src, opts, format, success);
    String::from_utf8(if success { out.stdout } else { out.stderr }).unwrap()
}

fn report(src: &str, opts: &[&str]) -> Value {
    serde_json::from_str(&run(src, opts, "json", true)).unwrap()
}

const TWO: &str = r#"2022-01-01 open Assets:IBKR
  returns-group: "First"
2022-01-01 open Assets:LYNX
  returns-group: "Second"
2022-01-01 open Assets:Bank
2022-01-01 * "Earlier lot"
  Assets:IBKR 10 XYZ {60 EUR}
  Assets:Bank -600 EUR
2023-01-01 price XYZ 100 EUR
2023-07-01 price XYZ 110 EUR
2023-07-02 * "Deposit and buy"
  Assets:LYNX 5 XYZ {110 EUR}
  Assets:Bank -550 EUR
2024-01-01 price XYZ 121 EUR
2024-01-02 price XYZ 900 EUR
"#;

#[test]
fn two_brokers_have_one_combined_return() {
    let opts = [
        "-i",
        "Assets:IBKR",
        "-i",
        "Assets:LYNX",
        "--start",
        "2023-01-02",
        "--end",
        "2024-01-01",
    ];
    let v = report(TWO, &opts);
    assert_eq!(v["opening"], "1000");
    assert_eq!(v["closing"], "1815");
    assert_eq!(v["deposits"], "550");
    assert_eq!(v["profit"], "265");
    assert_eq!(v["twr"], "0.21");
    assert!((v["xirr"].as_f64().unwrap() - 0.209873676).abs() < 1e-8);
    assert_eq!(v["local_gains"]["XYZ"], "265");
    assert_eq!(v["links"][0]["closing"], "1100");
    assert_eq!(v, report(TWO, &opts));
    let mut groups = opts.to_vec();
    groups.push("--by-group");
    let g = report(TWO, &groups);
    let mut total = g[0]["report"].clone();
    assert_eq!(
        total["request"].as_object_mut().unwrap().remove("grouped"),
        Some(Value::Bool(true))
    );
    assert_ne!(total["report_id"], v["report_id"]);
    total["report_id"] = v["report_id"].clone();
    assert_eq!(total, v);
    assert_eq!(g[1]["report"]["profit"], "210");
    assert_eq!(g[2]["report"]["profit"], "55");
    assert!(run(TWO, &opts, "text", true).contains("21.00"));
    assert!(run(TWO, &opts, "csv", true).contains("Period TWR,21.00"));
}

const CASH: &str = r#"2023-01-01 open Assets:Broker
2023-01-01 open Assets:Bank
2023-01-01 open Income:Div
2023-01-01 open Expenses:Fees
2023-01-01 open Expenses:Tax
2023-12-30 * "Earlier cash"
  Assets:Broker 100 EUR
  Assets:Bank -100 EUR
2024-01-01 * "Deposit"
  Assets:Broker 100 EUR
  Assets:Bank -100 EUR
2024-01-01 * "Distribution"
  Assets:Broker 15 EUR
  Income:Div -20 EUR
  Expenses:Fees 2 EUR
  Expenses:Tax 3 EUR
2024-01-01 * "Withdrawal"
  Assets:Broker -100 EUR
  Assets:Bank 100 EUR
"#;

#[test]
fn gross_inflows_and_outflows_stay_separate() {
    for (mode, profit, rate) in [
        ("gross", "20", "0.1"),
        ("pre-tax", "18", "0.09"),
        ("net", "15", "0.075"),
    ] {
        let r = report(
            CASH,
            &[
                "-i",
                "Assets:Broker",
                "--dividend",
                "Income:Div",
                "--fee",
                "Expenses:Fees",
                "--tax",
                "Expenses:Tax",
                "--treatment",
                mode,
                "--period",
                "ytd",
                "--end",
                "2024-01-01",
            ],
        );
        assert_eq!(r["net_profit"], "15");
        assert_eq!(r["deposits"], "100");
        assert_eq!(r["withdrawals"], "100");
        assert_eq!(r["closing"], "115");
        assert_eq!(r["profit"], profit);
        assert_eq!(r["twr"], rate);
        assert_eq!(r["market_change"], "0");
    }
}

#[test]
fn prior_close_can_never_use_a_future_quote_or_cost() {
    let opts = ["-i", "Assets:IBKR", "--period", "2023"];
    let err = run(TWO, &opts, "json", false);
    assert!(err.contains("2022-12-31") && err.contains("XYZ"), "{err}");
    let opts = [
        "-i",
        "Assets:IBKR",
        "--period",
        "qtd",
        "--end",
        "2023-08-03",
    ];
    let r = report(TWO, &opts);
    assert_eq!(r["request"]["start"], "2023-07-01");
    assert_eq!(r["closing"], "1100");
    assert!(
        r["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("days old"))
    );
    let mut strict = opts.to_vec();
    strict.extend(["--max-age-days", "2"]);
    assert!(run(TWO, &strict, "json", false).contains("days old"));
}

#[test]
fn price_chain_and_fx_are_reconciled() {
    let src = TWO
        .replace("100 EUR", "100 USD")
        .replace("110 EUR\n2023-07", "110 USD\n2023-07")
        .to_owned()
        + "2023-01-01 price USD 1 EUR\n2023-07-01 price USD 0.95 EUR\n";
    let r = report(
        &src,
        &[
            "-i",
            "Assets:IBKR",
            "--start",
            "2023-01-02",
            "--end",
            "2023-07-01",
        ],
    );
    assert_eq!(r["twr"], "0.045");
    assert_eq!(r["local_gains"]["XYZ"], "100");
    assert_eq!(r["denominations"]["XYZ"], "USD");
    assert_eq!(r["fx"], "-50.00");
    assert_eq!(r["profit"], "45.00");
    assert_eq!(r["market_change"], "95.00");
    assert_eq!(r["quotes"].as_array().unwrap().len(), 4);
}

#[test]
fn transit_is_counted_once_and_remains_in_opening_inventory() {
    let src = r#"2026-01-01 open Assets:A BTC "FIFO"
2026-01-01 open Assets:B BTC "FIFO"
2026-01-01 open Assets:Cash EUR
2026-01-02T09:00:00Z * "a"
  Assets:A 1 BTC {100 EUR}
  Assets:Cash
2026-01-02 price BTC 100 EUR
2026-06-10 price BTC 110 EUR
2026-06-10T10:00:00Z * "Move"
  transfer_id: "t"
  received: "2026-08-20T13:00:00Z"
  Assets:A -1 BTC
  Assets:B 1 BTC
2026-08-20 price BTC 160 EUR
2026-12-30 price BTC 180 EUR
"#;
    let r = report(
        src,
        &[
            "-i",
            "Assets:A",
            "-i",
            "Assets:B",
            "--start",
            "2026-07-01",
            "--end",
            "2026-08-21",
        ],
    );
    assert_eq!(r["opening"], "110");
    assert_eq!(r["closing"], "160");
    assert_eq!(r["deposits"], "0");
    assert_eq!(r["withdrawals"], "0");
    let r = report(src, &["-i", "Assets:A", "--period", "2026"]);
    assert_eq!(r["withdrawals"], "110");
    let r = report(src, &["-i", "Assets:B", "--period", "2026"]);
    assert_eq!(r["deposits"], "160");
    assert_eq!(r["profit"], "20");
}

#[test]
fn utc_day_rollover_and_dst_use_the_selected_zone() {
    let src = CASH.split("2024-01-01 *").next().unwrap().to_string()
        + r#"2024-03-30T23:15:00Z * "Timed"
  Assets:Broker 20 EUR
  Assets:Bank -20 EUR
"#;
    let opts = [
        "-i",
        "Assets:Broker",
        "--period",
        "1d",
        "--end",
        "2024-03-31",
    ];
    assert_eq!(report(&src, &opts)["opening"], "120");
    let mut local = opts.to_vec();
    local.extend(["--timezone", "Europe/Vienna"]);
    let r = report(&src, &local);
    assert_eq!(r["opening"], "100");
    assert_eq!(r["deposits"], "20");
    assert_eq!(
        r["utc_bounds"],
        serde_json::json!(["2024-03-30T23:00:00Z", "2024-03-31T22:00:00Z"])
    );
}

#[test]
fn liquidation_and_reentry_link_only_invested_days() {
    let src = CASH.split("2024-01-01 *").next().unwrap().to_string()
        + r#"2024-01-05 * "Exit"
  Assets:Broker -100 EUR
  Income:Div -10 EUR
  Assets:Bank 110 EUR
2024-05-01 * "Restart"
  Assets:Broker 220 EUR
  Assets:Bank -200 EUR
  Income:Div -20 EUR
"#;
    let r = report(
        &src,
        &[
            "-i",
            "Assets:Broker",
            "--dividend",
            "Income:Div",
            "--period",
            "2024",
        ],
    );
    assert_eq!(r["twr"], "0.21");
    assert_eq!(r["profit"], "30");
    assert!(r["xirr"].is_null());
    assert!(r["warnings"].to_string().contains("uniqueness"));
}

#[test]
fn selling_an_old_lot_does_not_count_preperiod_growth_twice() {
    let src = TWO.split("2023-07-02 *").next().unwrap().to_string()
        + r#"2022-01-01 open Income:Gains
2023-07-02 * "Sell"
  Assets:IBKR -10 XYZ {60 EUR} @ 110 EUR
  Assets:Bank 1100 EUR
  Income:Gains -500 EUR
"#;
    let v = report(
        &src,
        &[
            "-i",
            "Assets:IBKR",
            "--gain",
            "Income:Gains",
            "--start",
            "2023-01-02",
            "--end",
            "2023-12-31",
        ],
    );
    assert_eq!(v["profit"], "100");
    assert_eq!(v["realized_gains"], "500");
    assert_eq!(v["market_change"], "-400");
    assert_eq!(v["closing"], "0");
    assert_eq!(v["twr"], "0.1");
    assert_eq!(v["local_gains"]["XYZ"], "100");
}

#[test]
fn exact_fraction_security_filter_and_csv_rounding() {
    let src = r#"option "display_precision" "EUR:0.00"
2022-01-01 open Assets:Broker
2022-01-01 open Assets:Bank
2022-01-01 * "Earlier lot and cash"
  Assets:Broker 1 XYZ {3 EUR}
  Assets:Broker 7 EUR
  Assets:Bank -10 EUR
2022-12-31 price XYZ 3 EUR
2023-01-02 price XYZ 4 EUR
"#;
    let opts = [
        "-i",
        "Assets:Broker",
        "--period",
        "mtd",
        "--end",
        "2023-01-02",
    ];
    let r = report(src, &opts);
    assert_eq!(r["opening"], "10");
    assert_eq!(r["twr"], "0.1");
    let mut selected = opts.to_vec();
    selected.extend(["--security", "XYZ"]);
    let r = report(src, &selected);
    assert_eq!(r["opening"], "3");
    assert_eq!(r["twr"], "(1 / 3)");
    let csv = run(src, &selected, "csv", true);
    assert!(csv.contains("33.33") && !csv.contains(" / "), "{csv}");
}

#[test]
fn missing_intermediate_price_only_blocks_affected_figures() {
    let src = TWO
        .replace("2023-01-01 price XYZ 100 EUR", "")
        .replace("2023-07-01 price XYZ 110 EUR", "");
    let r = report(
        &src,
        &[
            "-i",
            "Assets:IBKR",
            "--period",
            "inception",
            "--end",
            "2024-01-01",
        ],
    );
    assert_eq!(r["closing"], "1210");
    assert_eq!(r["profit"], "610");
    assert!(r["xirr"].is_number());
    assert!(r["twr"].is_null());
    assert!(r["warnings"].to_string().contains("2022-01-01"));
}

#[test]
fn a_failed_balance_assertion_and_reversed_period_block_reporting() {
    let bad = TWO.to_string() + "2024-01-01 balance Assets:IBKR 9 XYZ\n";
    assert!(
        run(
            &bad,
            &["-i", "Assets:IBKR", "--period", "2024"],
            "json",
            false
        )
        .contains("E2001")
    );
    assert!(
        run(
            TWO,
            &[
                "-i",
                "Assets:IBKR",
                "--start",
                "2024-03-01",
                "--end",
                "2024-02-01"
            ],
            "json",
            false
        )
        .contains("precedes")
    );
}

#[test]
fn foreign_cash_and_dated_inverse_quotes_follow_the_requested_day() {
    let src = r#"2023-01-01 open Assets:Broker
2023-01-01 open Assets:Bank
2023-01-01 * "Earlier deposit"
  Assets:Broker 100 USD
  Assets:Bank -100 USD
2023-12-31 price USD 1 EUR
2024-01-01T22:59:59.999999999Z price EUR 2 USD
2024-01-01T23:00:00Z price EUR 4 USD
"#;
    let r = report(
        src,
        &[
            "-i",
            "Assets:Broker",
            "--cash",
            "USD",
            "--timezone",
            "Europe/Vienna",
            "--period",
            "ytd",
            "--end",
            "2024-01-01",
        ],
    );
    assert_eq!(r["twr"], "-0.5");
    assert_eq!(r["local_gains"]["USD"], "0");
    assert_eq!(r["fx"], "-50.0");
}

#[test]
fn no_invested_capital_and_total_loss_are_distinct() {
    let opts = [
        "-i",
        "Assets:LYNX",
        "--start",
        "2023-01-02",
        "--end",
        "2023-01-05",
    ];
    let empty = report(TWO, &opts);
    assert!(empty["twr"].is_null());
    assert!(
        empty["warnings"]
            .to_string()
            .contains("no invested capital")
    );
    let loss = report(
        &(TWO.to_string() + "2023-01-04 price XYZ 0 EUR\n"),
        &[
            "-i",
            "Assets:IBKR",
            "--start",
            "2023-01-02",
            "--end",
            "2023-01-05",
        ],
    );
    assert_eq!(loss["profit"], "-1000");
    assert_eq!(loss["twr"], "-1");
    assert_eq!(loss["annualized_twr"], -1.0);
}

#[test]
fn a_corrected_mark_changes_the_snapshot_and_the_result() {
    let opts = [
        "-i",
        "Assets:IBKR",
        "--period",
        "365d",
        "--end",
        "2024-01-01",
    ];
    let original = report(TWO, &opts);
    let revised = report(&TWO.replace("121 EUR", "122 EUR"), &opts);
    assert_ne!(original["snapshot"], revised["snapshot"]);
    assert_eq!(original["profit"], "210");
    assert_eq!(revised["profit"], "220");
    assert_eq!(original, report(TWO, &opts));
}

// Regression checks for portfolio boundaries, valuation and numerical stability.
const BOOK: &str = r#"2023-01-01 open Assets:B
2023-01-01 open Assets:Bank
2023-01-01 open Income:Div
2023-01-01 open Expenses:Fees
2023-01-01 open Income:Gain
"#;
fn funded() -> String {
    BOOK.to_owned()
        + r#"2023-12-01 * "Earlier deposit"
  Assets:B 100 EUR
  Assets:Bank -100 EUR
"#
}
fn stock() -> String {
    BOOK.to_owned()
        + r#"2023-12-01 * "Earlier purchase"
  Assets:B 1 XYZ {100 EUR}
  Assets:Bank -100 EUR
2023-12-31 price XYZ 100 EUR
"#
}
#[test]
fn compound_change_stays_outside_the_portfolio() {
    let src = funded()
        + r#"2023-12-01 open Assets:Change
2024-01-02 * "Broker and savings"
  Assets:Bank -1000 EUR
  Assets:B 100 EUR
  Assets:Change 900 EUR
2024-01-02 * "Interest"
  Assets:B 20 EUR
  Income:Div -20 EUR
"#;
    let v = report(
        &src,
        &[
            "-i",
            "Assets:B",
            "--interest",
            "Income:Div",
            "--period",
            "2024",
        ],
    );
    assert_eq!(v["deposits"], "100");
    assert_eq!(v["withdrawals"], "0");
    assert_eq!(v["twr"], "0.1");
}

const MOVE: &str = r#"2023-01-01 open Assets:B BTC "FIFO"
2023-01-01 open Assets:D BTC "FIFO"
2023-01-01 open Equity:Seed EUR
2023-01-01 open Expenses:Fees
2023-10-01 * "Buy"
  Assets:B 2 BTC {100 EUR}
  Equity:Seed -200 EUR
2023-11-02 * "Already in D"
  Assets:D 1 BTC {100 EUR}
  Equity:Seed -100 EUR
2023-12-31 price BTC 100 EUR
2024-01-01T10:00:00Z * "Send"
  transfer_id: "one"
  received: "2024-01-01T10:00:00Z"
  Assets:B -1 BTC
  Assets:D 1 BTC
  Assets:B -0.1 BTC
  Expenses:Fees 0.1 BTC
2024-01-01 price BTC 110 EUR
2024-01-02 price BTC 120 EUR
"#;

#[test]
fn immediate_and_delayed_receipts_exclude_senders_fees() {
    for t in ["10:00:00Z", "10:00:00.000000001Z"] {
        let src = MOVE.replace(
            "received: \"2024-01-01T10:00:00Z\"",
            &format!("received: \"2024-01-01T{t}\""),
        );
        let v = report(
            &src,
            &["-i", "Assets:D", "--period", "ytd", "--end", "2024-01-01"],
        );
        assert_eq!(v["deposits"], "110");
        assert_eq!(v["withdrawals"], "0");
        assert_eq!(v["twr"], "(1 / 21)");
    }
    let different=MOVE.replace("2023-10-01 *", "2023-01-02 open Assets:F\n2023-01-02 open Equity:Other\n2023-01-02 * \"F\"\n  Assets:F 100 USD\n  Equity:Other -100 USD\n2023-10-01 *")
        .replace("Assets:B -0.1 BTC","Assets:F -10 USD").replace("Expenses:Fees 0.1 BTC","Expenses:Fees 10 USD");
    let v = report(&different, &["-i", "Assets:D", "--period", "2024"]);
    assert_eq!(v["deposits"], "110");
}

#[test]
fn transit_follows_endpoints_even_under_the_assets_root() {
    let src = MOVE
        .replace("Assets:D", "Liabilities:D")
        .replace(
            "received: \"2024-01-01T10:00:00Z\"",
            "received: \"pending\"",
        )
        .replace("  Assets:B -0.1 BTC\n  Expenses:Fees 0.1 BTC\n", "");
    let opts = ["-i", "Assets", "--period", "ytd", "--end", "2024-01-02"];
    let v = report(&src, &opts);
    assert_eq!(v["closing"], "120");
    assert_eq!(v["withdrawals"], "110");
    let v = report(&src, &[&opts[..], &["-i", "Liabilities:D"]].concat());
    assert_eq!(v["closing"], "360");
    assert_eq!(v["withdrawals"], "0");
}

#[test]
fn nested_cost_rules_survive_group_selection() {
    let src = funded()
        .replace(
            "open Assets:B\n",
            "open Assets:B\n  returns-group: \"Only\"\n",
        )
        .replace(
            "open Expenses:Fees",
            "open Expenses:Costs\n  returns-group: \"Only\"\n2023-01-01 open Expenses:Costs:Fees",
        )
        + r#"2024-01-05 * "charged"
  Assets:B -10 EUR
  Expenses:Costs:Fees 10 EUR
"#;
    let rows = report(
        &src,
        &[
            "-i",
            "Assets:B",
            "--income",
            "Expenses:Costs",
            "--fee",
            "Expenses:Costs:Fees",
            "--treatment",
            "gross",
            "--by-group",
            "--period",
            "2024",
        ],
    );
    assert_eq!(rows[0]["report"]["profit"], "0");
    let mut parent = rows[0]["report"]["request"].clone();
    assert_eq!(
        parent.as_object_mut().unwrap().remove("grouped"),
        Some(Value::Bool(true))
    );
    assert_eq!(rows[1]["report"]["group_selection"], parent);
    assert_eq!(rows[1]["report"]["profit"], "0");
    assert_eq!(rows[1]["report"]["fees"], "10");
}

#[test]
fn twr_detects_nonpositive_intermediate_marks_even_without_a_flow() {
    for src in [
        stock() + "2024-01-01 price XYZ 0 EUR\n2024-01-02 price XYZ 125 EUR\n",
        funded()
            + r#"2024-01-01 * "expense"
  Expenses:Fees 150 EUR
  Assets:B -150 EUR
2024-01-02 * "positive"
  Assets:B 200 EUR
  Income:Div -200 EUR
"#,
    ] {
        let v = report(
            &src,
            &[
                "-i",
                "Assets:B",
                "--fee",
                "Expenses:Fees",
                "--dividend",
                "Income:Div",
                "--period",
                "ytd",
                "--end",
                "2024-01-02",
            ],
        );
        assert!(v["twr"].is_null(), "{v}");
        assert!(v["warnings"].to_string().contains("nonpositive"));
    }
}
#[test]
fn tiny_outlays_must_reconstruct_the_actual_final_balance() {
    let src = BOOK.to_owned()
        + r#"2023-12-31 * "Seed"
  Assets:B 0.00000001 EUR
  Assets:Bank -0.00000001 EUR
2024-12-30 * "add"
  Assets:B 0.00000001 EUR
  Assets:Bank -0.00000001 EUR
2025-12-30 * "gain"
  Assets:B 99.99999998 EUR
  Income:Div -99.99999998 EUR
"#;
    let v = report(
        &src,
        &[
            "-i",
            "Assets:B",
            "--dividend",
            "Income:Div",
            "--start",
            "2024-01-01",
            "--end",
            "2025-12-30",
        ],
    );
    let growth = 1.0 + v["xirr"].as_f64().unwrap();
    assert!(((growth * growth + growth) * 1e-8 - 100.0).abs() < 1e-8);
}
#[test]
fn short_loss_survives_annualization_limits() {
    for price in [95, 90, 1000] {
        let v = report(
            &(stock() + &format!("2024-01-01 price XYZ {price} EUR\n")),
            &["-i", "Assets:B", "--period", "ytd", "--end", "2024-01-01"],
        );
        assert!((v["period_mwr"].as_f64().unwrap() - f64::from(price - 100) / 100.0).abs() < 1e-12);
        if price != 95 {
            assert!(v["annualized_twr"].is_null());
            assert!(v["xirr"].is_null());
        }
    }
}
#[test]
fn unrecognized_scope_cannot_collect_dividends() {
    let src = funded() + "2024-06-01 * \"Div\"\n  Income:Div -10 EUR\n  Assets:B 10 EUR\n";
    for (flag, value) in [("-i", "Assets:Typo"), ("--security", "NOP")] {
        assert!(
            run(
                &src,
                &[
                    "-i",
                    "Assets:B",
                    flag,
                    value,
                    "--dividend",
                    "Income:Div",
                    "--period",
                    "2024"
                ],
                "json",
                false
            )
            .contains(value)
        );
    }
}
#[test]
fn sold_foreign_holdings_stop_exposure_at_disposal() {
    let src = stock().replace("EUR", "USD")
        + r#"2023-12-31 price USD 1 EUR
2024-01-01 * "Sold to outside"
  Assets:B -1 XYZ {100 USD} @ 120 USD
  Assets:Bank 120 USD
  Income:Gain -20 USD
2024-01-01 price USD 1 EUR
2024-01-02 price USD 0.50 EUR
"#;
    for end in ["2024-01-01", "2024-01-02"] {
        let v = report(
            &src,
            &[
                "-i",
                "Assets:B",
                "--gain",
                "Income:Gain",
                "--period",
                "ytd",
                "--end",
                end,
            ],
        );
        assert_eq!(v["fx"], "0");
        assert_eq!(v["market_change"], "0");
        assert_eq!(v["profit"], "20");
    }
}
#[test]
fn partial_sale_retains_only_the_remaining_fx_exposure() {
    let src = stock()
        .replace("EUR", "USD")
        .replace("1 XYZ", "2 XYZ")
        .replace("-100 USD", "-200 USD")
        + r#"2023-12-31 price USD 1 EUR
2024-01-01 * "Partial sale"
  Assets:B -1 XYZ {100 USD} @ 120 USD
  Assets:Bank 120 USD
  Income:Gain -20 USD
2024-01-02 price XYZ 120 USD
2024-01-02 price USD 0.50 EUR
"#;
    let v = report(
        &src,
        &[
            "-i",
            "Assets:B",
            "--gain",
            "Income:Gain",
            "--period",
            "ytd",
            "--end",
            "2024-01-02",
        ],
    );
    assert_eq!(v["local_gains"]["XYZ"], "40");
    assert_eq!(v["realized_gains"], "20");
    assert_eq!(
        v["fx"]
            .as_str()
            .unwrap()
            .parse::<rustledger_core::Number>()
            .unwrap(),
        rustledger_core::Number::from(-50)
    );
    assert_eq!(v["profit"], "-20.00");
    // The annualized estimate approaches -1. The two-day rate still
    // solves 200 * growth^2 = 120 * growth + 60.
    let growth = (1.0 + v["period_mwr"].as_f64().unwrap()).sqrt();
    assert!((200.0 * growth * growth - 120.0 * growth - 60.0).abs() < 1e-9);
}
#[test]
fn fresh_cross_rate_beats_stale_direct_but_not_same_day_direct() {
    let src = stock() + "2024-01-02 price XYZ 110 USD\n2024-01-02 price USD 1 EUR\n";
    let args = [
        "-i",
        "Assets:B",
        "--max-age-days",
        "1",
        "--period",
        "ytd",
        "--end",
        "2024-01-02",
    ];
    assert_eq!(report(&src, &args)["closing"], "110");
    assert_eq!(
        report(&(src + "2024-01-02 price XYZ 105 EUR\n"), &args)["closing"],
        "105"
    );
}
#[test]
fn actual_currency_conversion_uses_settled_amount() {
    for quote in ["", "2024-01-02 price USD 0.9 EUR\n"] {
        let src = funded()
            + "2024-01-02 * \"Funding with exchange\"\n  Assets:B 80 EUR\n  Assets:Bank -100 USD @ 0.80 EUR\n"
            + quote;
        let v = report(
            &src,
            &[
                "-i",
                "Assets:B",
                "--cash",
                "USD",
                "--period",
                "ytd",
                "--end",
                "2024-01-02",
            ],
        );
        assert_eq!(v["deposits"], "80.00");
        assert_eq!(v["profit"], "0.00");
        assert_eq!(v["twr"], "0");
    }
}
#[test]
fn report_zone_never_changes_the_ledger_revision() {
    let src = stock() + "2024-01-01T23:00:00Z price XYZ 120 EUR\n";
    let load = |zone: &str| {
        report(
            &src,
            &[
                "--timezone",
                zone,
                "-i",
                "Assets:B",
                "--period",
                "ytd",
                "--end",
                "2024-01-01",
            ],
        )
    };
    let utc = load("UTC");
    let local = load("Europe/Vienna");
    assert_ne!(utc["closing"], local["closing"]);
    assert_eq!(local["snapshot"], utc["snapshot"]);
    assert_ne!(local["report_id"], utc["report_id"]);
    assert_eq!(load("Europe/Vienna"), local);
}

const PERIOD: &[&str] = &["-i", "Assets:B", "--period", "ytd", "--end", "2024-01-02"];

#[test]
fn cash_cross_rates_never_use_shares_or_nonpositive_fx() {
    let source = funded().replace("EUR", "USD") + "2023-12-31 price USD 1 EUR\n";
    for price in ["0", "110"] {
        let v = report(
            &(source.clone()
                + &format!("2024-01-02 price XYZ 100 USD\n2024-01-02 price XYZ {price} EUR\n")),
            PERIOD,
        );
        assert_eq!(v["closing"], "100");
        assert_eq!(v["twr"], "0");
        assert_eq!(v["fx"], "0");
    }
    for invalid in ["USD 0 EUR", "EUR 0 USD", "USD -1 EUR", "EUR -1 USD"] {
        assert!(
            run(
                &(source.clone() + &format!("2024-01-02 price {invalid}\n")),
                PERIOD,
                "json",
                false
            )
            .contains("no price")
        );
    }
    for (first, second) in [("-2", "1"), ("2", "-1"), ("-2", "-1")] {
        let prices =
            format!("2024-01-02 price USD {first} GBP\n2024-01-02 price GBP {second} EUR\n");
        assert_eq!(
            report(&(source.clone() + &prices), PERIOD)["closing"],
            "100"
        );
    }
    let via = source + "2024-01-02 price USD 2 USDT\n2024-01-02 price USDT 0.6 EUR\n";
    assert_eq!(report(&via, PERIOD)["closing"], "100");
    assert_eq!(
        report(&via, &[PERIOD, &["--cash", "USDT"]].concat())["closing"],
        "120.0"
    );
}

#[test]
fn funding_is_independent_of_which_leg_quotes_the_rate() {
    for (broker, bank) in [
        ("", " @ 0.8 EUR"),
        ("", " @@ 80 EUR"),
        (" @ 1.25 USD", ""),
        (" @@ 100 USD", ""),
    ] {
        for mark in ["", "2024-01-02 price USD 0.90 EUR\n"] {
            let src = funded()
                + &format!(
                    "2024-01-02 * \"convert\"\n  Assets:B 80 EUR{broker}\n  Assets:Bank -100 USD{bank}\n{mark}"
                );
            let v = report(&src, PERIOD);
            assert_eq!(v["twr"], "0");
            assert_eq!(v["closing"], "180");
            assert_eq!(
                v["deposits"]
                    .as_str()
                    .unwrap()
                    .parse::<rustledger_core::Number>()
                    .unwrap(),
                rustledger_core::Number::from(80)
            );
        }
    }
}

#[test]
fn exchange_is_resolved_before_converting_to_a_third_currency() {
    for (broker, bank) in [("", " @ 0.75 GBP"), (" @@ 100 USD", "")] {
        let src = funded()
            + &format!(
                r#"2024-01-02 * "conversion"
  Assets:B 75 GBP{broker}
  Assets:Bank -100 USD{bank}
2024-01-02 price USD 0.90 EUR
2024-01-02 price GBP 1.10 EUR
"#
            );
        let v = report(&src, PERIOD);
        assert_eq!(v["twr"], "0");
        assert_eq!(v["closing"], "182.50");
    }
}

#[test]
fn inception_uses_the_first_selected_holding() {
    let src = BOOK.to_owned()
        + r#"2023-01-02 open Assets:B:Fees
2023-02-01 * "pre-opening fee charged elsewhere"
  Assets:B:Fees 1 EUR
  Assets:Bank -1 EUR
2024-01-01 * "invest"
  Assets:B 100 EUR
  Assets:Bank -100 EUR
2024-12-30 * "earn"
  Assets:B 10 EUR
  Income:Div -10 EUR
"#;
    let v = report(
        &src,
        &[
            "-i",
            "Assets:B",
            "--dividend",
            "Income:Div",
            "--fee",
            "Assets:B:Fees",
            "--period",
            "inception",
            "--end",
            "2024-12-30",
        ],
    );
    assert_eq!(v["request"]["start"], "2024-01-01");
    assert_eq!(v["twr"], "0.1");
    assert_eq!(v["profit"], "10");
}

#[test]
fn investment_parent_keeps_linked_fee_in_group() {
    let src = funded()
        .replace(
            "open Assets:B\n",
            "open Assets:B\n  returns-group: \"Only\"\n",
        )
        .replace("Expenses:Fees", "Assets:B:Fees")
        + "2024-01-02 * \"fee\"\n  Assets:B -10 EUR\n  Assets:B:Fees 10 EUR\n";
    let rows = report(
        &src,
        &[PERIOD, &["--by-group", "--fee", "Assets:B:Fees"]].concat(),
    );
    assert_eq!(rows[0]["report"]["twr"], "-0.1");
    let mut parent = rows[0]["report"]["request"].clone();
    assert_eq!(
        parent.as_object_mut().unwrap().remove("grouped"),
        Some(Value::Bool(true))
    );
    assert_eq!(rows[1]["report"]["group_selection"], parent);
    assert_eq!(rows[1]["report"]["twr"], "-0.1");
}

#[test]
fn booked_gain_determines_unpriced_sale_proceeds() {
    let src = stock().replace("EUR", "USD")
        + r#"2023-12-31 price USD 1 EUR
2024-01-02 * "Sell"
  Assets:B -1 XYZ {100 USD}
  Assets:Bank 120 USD
  Income:Gain -20 USD
2024-01-02 price USD 0.80 EUR
"#;
    for mark in ["", "2024-01-02 price XYZ 180 USD\n"] {
        let v = report(
            &(src.clone() + mark),
            &[PERIOD, &["--gain", "Income:Gain"]].concat(),
        );
        assert_eq!(v["local_gains"]["XYZ"], "20");
        assert_eq!(v["withdrawals"], "96.00");
        assert_eq!(v["entries"][0]["consideration"]["number"], "-120");
    }
}

#[test]
fn unrelated_cash_postings_do_not_rebase_in_kind_transfers() {
    let src = BOOK.to_owned()
        + r#"2023-01-01 open Assets:Cash
2023-12-01 * "Buy at bank"
  Assets:Bank 1 XYZ {100 USD}
  Assets:Cash -100 USD
2024-01-01 * "In kind"
  Assets:Bank -1 XYZ {100 USD}
  Assets:B 1 XYZ {100 USD}
  Assets:Cash -1 EUR
  Expenses:Fees 1 EUR
2024-01-01 price XYZ 130 USD
2024-01-01 price USD 1 EUR
2024-01-02 price USD 0.9 EUR
"#;
    let v = report(&src, PERIOD);
    assert_eq!(v["local_gains"]["XYZ"], "0");
    assert_eq!(v["fx"], "-13.0");
    assert_eq!(v["deposits"], "130");
}

#[test]
fn unrelated_events_do_not_force_stale_valuations() {
    for other in [
        "2024-01-03 price DOG 6 EUR\n",
        "2024-01-03 * \"outside\"\n  Assets:Bank -5 EUR\n  Expenses:Fees 5 EUR\n",
    ] {
        let v = report(
            &(stock() + other + "2024-01-05 price XYZ 110 EUR\n"),
            &[
                "-i",
                "Assets:B",
                "--period",
                "ytd",
                "--end",
                "2024-01-05",
                "--max-age-days",
                "1",
            ],
        );
        assert_eq!(v["twr"], "0.1");
        assert_eq!(v["links"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn cancelling_external_currency_needs_no_quote() {
    let src = funded()
        + r#"2023-01-05 open Assets:Change
2024-01-01 * "Funding, savings"
  Assets:B 10 EUR
  Assets:Bank -10 EUR
  Assets:Bank -3 CAD
  Assets:Change 3 CAD
"#;
    let v = report(&src, PERIOD);
    assert_eq!(v["deposits"], "10");
    assert_eq!(v["withdrawals"], "0");
    assert_eq!(v["twr"], "0");
    assert!(
        run(
            &src.replace("Assets:Change 3 CAD", "Assets:B 3 CAD"),
            PERIOD,
            "json",
            false
        )
        .contains("CAD")
    );
}

#[test]
fn transfer_warnings_follow_both_endpoints_through_transit() {
    for time in ["10:00:00Z", "10:00:00.000000001Z"] {
        let src = MOVE
            .replace(
                "2023-01-01 open Assets:D",
                "  returns-group: \"First\"\n2023-01-01 open Assets:D",
            )
            .replace(
                "2023-01-01 open Equity:Seed",
                "  returns-group: \"Second\"\n2023-01-01 open Equity:Seed",
            )
            .replace(
                "received: \"2024-01-01T10:00:00Z\"",
                &format!("received: \"2024-01-01T{time}\""),
            );
        let out = execute(
            &src,
            &[PERIOD, &["-i", "Assets:D", "--by-group"]].concat(),
            "json",
            true,
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stderr)
                .matches("not self-contained")
                .count(),
            2
        );
    }
}

#[test]
fn finite_but_unreliable_annual_rates_are_omitted() {
    let v = report(
        &(stock() + "2024-01-01 price XYZ 90.30 EUR\n"),
        &["-i", "Assets:B", "--period", "1d", "--end", "2024-01-01"],
    );
    assert!(v["annualized_twr"].is_null() && v["xirr"].is_null());
    assert_eq!(v["period_mwr"], -0.097);
}

#[test]
fn all_selected_categories_must_exist() {
    for flag in [
        "--fee",
        "--income",
        "--gain",
        "--dividend",
        "--interest",
        "--tax",
    ] {
        assert!(
            run(
                &funded(),
                &[PERIOD, &[flag, "Expenses:Feez"]].concat(),
                "json",
                false
            )
            .contains("Expenses:Feez")
        );
    }
}

#[test]
fn timed_close_wins_on_the_local_day_across_utc_midnight() {
    for t in ["2023-12-31T23:59:59Z", "2024-01-01T00:00:00Z"] {
        let src = stock() + &format!("2024-01-01 price XYZ 110 EUR\n{t} price XYZ 120 EUR\n");
        let v = report(&src, &[PERIOD, &["--timezone", "Asia/Nicosia"]].concat());
        assert_eq!(v["closing"], "120");
        assert_eq!(v["opening"], "100");
    }
}

// Daily v4: changing the presentation of a trade must not change its economics.
#[test]
fn transfer_fees_follow_the_payer_even_when_the_category_is_selected() {
    let source = MOVE.replace(
        "2023-11-02 * \"Already in D\"\n  Assets:D 1 BTC {100 EUR}\n  Equity:Seed -100 EUR\n",
        "",
    ) + "2024-01-03 price BTC 130 EUR\n2024-01-04 price BTC 140 EUR\n";
    for (time, amount, profit, twr) in [
        ("pending", "0", "0", Value::Null),
        ("2024-01-01T10:00:00Z", "110", "30", Value::from("(3 / 11)")),
        ("2024-01-03T11:00:00Z", "130", "10", Value::from("(1 / 13)")),
    ] {
        let src = source.replace(
            "received: \"2024-01-01T10:00:00Z\"",
            &format!("received: \"{time}\""),
        );
        let v = report(
            &src,
            &[
                "-i",
                "Assets:D",
                "--fee",
                "Expenses:Fees",
                "--period",
                "ytd",
                "--end",
                "2024-01-04",
            ],
        );
        assert_eq!(v["deposits"], amount);
        assert_eq!(v["fees"], "0");
        assert_eq!(v["profit"], profit);
        assert_eq!(v["twr"], twr);
        let payer = report(&src, &[PERIOD, &["--fee", "Expenses:Fees"]].concat());
        assert_eq!(payer["fees"], "11.0");
        let fee = payer["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "fee")
            .unwrap();
        assert_eq!(fee["payment_evidence"], "explicit");
        assert_eq!(fee["payments"][0]["evidence"], "explicit");
    }
}

#[test]
fn cash_only_portfolio_uses_trade_settlement_in_both_directions() {
    for price in ["", "2024-01-02 price XYZ 140 EUR\n"] {
        for explicit in [false, true] {
            let buy = if explicit { " @ 100 EUR" } else { "" };
            let sell = if explicit { " @ 120 EUR" } else { "" };
            let src = funded()
                + &format!(
                    r#"2024-01-01 * "Buy"
  Assets:B -100 EUR
  Assets:Bank 1 XYZ {{100 EUR}}{buy}
2024-01-02 * "Sell"
  Assets:Bank -1 XYZ {{100 EUR}}{sell}
  Assets:B 120 EUR
  Income:Gain -20 EUR
{price}"#
                );
            for opts in [
                PERIOD.to_vec(),
                [PERIOD, &["--gain", "Income:Gain"]].concat(),
            ] {
                let v = report(&src, &opts);
                assert_eq!(v["withdrawals"], "100");
                assert_eq!(v["deposits"], "120");
                assert_eq!(v["profit"], "0");
                assert_eq!(v["realized_gains"], "0");
                assert_eq!(v["twr"], "0");
            }
        }
    }
}

#[test]
fn multiple_execution_rates_use_exact_aggregate_settlement() {
    for legs in [
        "  Assets:B 80 EUR @ 1.25 USD\n  Assets:B 85 EUR @@ 100 USD\n  Assets:Bank -200 USD",
        "  Assets:B 165 EUR\n  Assets:Bank -100 USD @ 0.80 EUR\n  Assets:Bank -100 USD @ 0.85 EUR",
        "  Assets:B 165 EUR @@ 200 USD\n  Assets:Bank -200 USD",
    ] {
        for quote in ["", "2024-01-02 price USD 0.90 EUR\n"] {
            let src = funded() + &format!("2024-01-02 * \"Exchange\"\n{legs}\n{quote}");
            let v = report(&src, PERIOD);
            assert_eq!(v["closing"], "265");
            assert_eq!(v["twr"], "0");
            assert_eq!(
                v["deposits"]
                    .as_str()
                    .unwrap()
                    .parse::<rustledger_core::Number>()
                    .unwrap(),
                rustledger_core::Number::from(165)
            );
        }
    }
}

#[test]
fn tagged_parent_preserves_investments_nested_under_costs() {
    let src = funded().replace(
        "open Assets:B\n",
        "open Assets:B\n  returns-group: \"Only\"\n",
    ) + r#"2023-01-01 open Assets:B:Fees
2023-01-01 open Assets:B:Fees:Invest
2023-12-03 * "More"
  Assets:B:Fees:Invest 200 EUR
  Assets:Bank -200 EUR
2024-01-01 * "Fee"
  Assets:B -10 EUR
  Assets:B:Fees 10 EUR
"#;
    let r = report(
        &src,
        &[
            PERIOD,
            &[
                "--by-group",
                "-i",
                "Assets:B:Fees:Invest",
                "--fee",
                "Assets:B:Fees",
            ],
        ]
        .concat(),
    );
    for row in r.as_array().unwrap() {
        let v = &row["report"];
        assert_eq!(v["opening"], "300");
        assert_eq!(v["closing"], "290");
        assert_eq!(v["twr"], "(-1 / 30)");
    }
}

#[test]
fn replacement_lot_restarts_fx_exposure_independently_of_posting_order() {
    for price in ["", " @ 120 USD"] {
        for reversed in [false, true] {
            let mut rows = [
                format!("  Assets:B -1 XYZ {{100 USD}}{price}"),
                "  Assets:B 1 XYZ {120 USD}".into(),
            ];
            if reversed {
                rows.reverse();
            }
            let src = stock().replace("EUR", "USD")
                + &format!(
                    r#"2023-12-31 price USD 1 EUR
2024-01-02 price USD 0.8 EUR
2024-01-02 price XYZ 120 USD
2024-01-02 * "Sell and buy"
{}
  Income:Gain -20 USD
2024-01-03 price USD 0.7 EUR
"#,
                    rows.join("\n")
                );
            let v = report(
                &src,
                &[
                    "-i",
                    "Assets:B",
                    "--gain",
                    "Income:Gain",
                    "--period",
                    "ytd",
                    "--end",
                    "2024-01-03",
                ],
            );
            assert_eq!(v["fx"], "-32.0");
            assert_eq!(v["local_gains"]["XYZ"], "20");
            assert_eq!(v["profit"], "-16.0");
        }
    }
}

#[test]
fn newer_valid_cross_replaces_an_invalid_direct_or_inverse_observation() {
    for invalid in ["USD 0 EUR", "EUR 0 USD", "USD -1 EUR"] {
        let src = funded().replace("EUR", "USD")
            + &format!(
                "2024-01-01 price {invalid}\n2024-01-02 price USD 0.8 GBP\n2024-01-02 price GBP 1.25 EUR\n"
            );
        let v = report(
            &src,
            &["-i", "Assets:B", "--period", "1d", "--end", "2024-01-03"],
        );
        assert_eq!(v["opening"], "100.000");
        assert_eq!(v["twr"], "0");
        assert!(
            run(
                &src.replace("2024-01-02 price", "2023-12-31 price"),
                &["-i", "Assets:B", "--period", "1d", "--end", "2024-01-03"],
                "json",
                false
            )
            .contains("no price")
        );
    }
}

#[test]
fn period_mwr_must_reproduce_a_nearly_total_loss() {
    let src = stock().replace("price XYZ 100 EUR", "price XYZ 7500000000000000 EUR")
        + "2024-01-02 price XYZ 1 EUR\n";
    let v = report(&src, PERIOD);
    assert_eq!(v["twr"], "(-7499999999999999 / 7500000000000000)");
    assert!(v["period_mwr"].is_null());
    assert!(v["warnings"].to_string().contains("Period MWR"));
}

#[test]
fn replayable_group_identity_distinguishes_standalone_reports() {
    let src = MOVE.replace(
        "2023-01-01 open Assets:D",
        "  returns-group: \"First\"\n2023-01-01 open Assets:D",
    );
    let opts = [PERIOD, &["-i", "Assets:D", "--by-group"]].concat();
    let grouped = report(&src, &opts);
    let g = &grouped[1]["report"];
    let solo = report(&src, PERIOD);
    assert_eq!(g["group_selection"], solo["request"]);
    assert_eq!(g["request"]["group"], "First");
    assert_eq!(g["request"]["investments"].as_array().unwrap().len(), 2);
    assert_ne!(g["report_id"], solo["report_id"]);
    assert!(g["warnings"].to_string().contains("internal"));
    assert_eq!(grouped, report(&src, &opts));
    let bad = execute(
        &src,
        &[&opts[..], &["-i", "Assets:Typo"]].concat(),
        "json",
        false,
    );
    let rows: Value = serde_json::from_slice(&bad.stdout).unwrap();
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .all(|row| row["error"].as_str().unwrap().contains("Assets:Typo"))
    );
}

fn exact(v: &Value, field: &str, expected: &str) {
    use rustledger_core::Number;
    let actual = v[field].as_str().unwrap().parse::<Number>().unwrap();
    assert_eq!(actual, expected.parse::<Number>().unwrap(), "{field}: {v}");
}

#[test]
fn cash_only_foreign_trades_use_the_settled_cash() {
    for price in ["", "2024-01-02 price USD 0.9 EUR\n"] {
        for quote in ["@ 1.25 USD", "@@ 100 USD"] {
            let buy = funded()
                + &format!(
                    "2024-01-02 * \"Buy\"\n  Assets:B -80 EUR {quote}\n  Assets:Bank 1 XYZ {{100 USD}}\n{price}"
                );
            let r = report(&buy, PERIOD);
            exact(&r, "withdrawals", "80");
            exact(&r, "closing", "20");
            exact(&r, "twr", "0");
            assert_eq!(r["xirr"], 0.0);
        }
        let sale = funded()
            + "2023-12-10 * \"Buy\"\n  Assets:Bank 1 XYZ {100 USD}\n  Assets:Bank -100 USD\n2024-01-02 * \"Sale\"\n  Assets:B 96 EUR @ 1.25 USD\n  Assets:Bank -1 XYZ {100 USD} @ 120 USD\n  Income:Gain -20 USD\n"
            + price;
        for args in [
            PERIOD.to_vec(),
            [PERIOD, &["--gain", "Income:Gain"]].concat(),
        ] {
            let r = report(&sale, &args);
            exact(&r, "deposits", "96");
            exact(&r, "profit", "0");
            exact(&r, "twr", "0");
        }
    }
}

#[test]
fn transferred_basis_is_preserved_even_with_a_price() {
    for annotation in ["", " @ 130 EUR", " @@ 130 EUR"] {
        let src = stock()
            + &format!(
                "2024-01-02 * \"Move\"\n  Assets:B -1 XYZ {{100 EUR}}\n  Assets:Bank 1 XYZ {{100 EUR}}{annotation}\n2024-01-02 price XYZ 130 EUR\n"
            );
        let sender = report(&src, PERIOD);
        let recipient = report(
            &src,
            &[
                "-i",
                "Assets:Bank",
                "--security",
                "XYZ",
                "--period",
                "ytd",
                "--end",
                "2024-01-02",
            ],
        );
        exact(&sender, "withdrawals", "130");
        exact(&sender, "profit", "30");
        exact(&recipient, "deposits", "130");
        exact(&recipient, "profit", "0");
    }
}

#[test]
fn exchange_boundary_does_not_depend_on_reporting_unit() {
    for rows in [
        "  Assets:B 100 USD @ 0.8 EUR\n  Assets:Bank -80 EUR",
        "  Assets:B 100 USD\n  Assets:Bank -80 EUR @@ 100 USD",
    ] {
        let src = funded()
            + &format!(
                "2023-12-31 price EUR 1 GBP\n2024-01-02 * \"FX\"\n{rows}\n2024-01-02 price USD 0.9 EUR\n2024-01-02 price USD 0.9 GBP\n"
            );
        for currency in ["EUR", "GBP"] {
            let r: Value = serde_json::from_slice(
                &execute_currency(&src, PERIOD, "json", true, currency).stdout,
            )
            .unwrap();
            exact(&r, "deposits", "90");
            exact(&r, "profit", "0");
            exact(&r, "twr", "0");
        }
    }
}

#[test]
fn zero_fx_execution_is_invalid_on_either_side() {
    for rows in [
        "  Assets:B 100 USD @ 0 EUR\n  Assets:Bank 0 EUR",
        "  Assets:B 0 EUR\n  Assets:Bank -100 USD @@ 0 EUR",
    ] {
        let src =
            funded() + &format!("2024-01-02 * \"FX\"\n{rows}\n2024-01-02 price USD 0.9 EUR\n");
        assert!(run(&src, PERIOD, "json", false).contains("nonpositive exchange rate"));
    }
}

#[test]
fn fee_is_separate_from_conversion_even_with_split_fills() {
    for (rows, deposit) in [
        (
            "  Assets:B 80 EUR @ 1.25 USD\n  Assets:Bank -102 USD",
            "81.8",
        ),
        (
            "  Assets:B 80 EUR @ 1.25 USD\n  Assets:Bank -100 USD\n  Assets:Bank -2 USD",
            "81.8",
        ),
        (
            "  Assets:B 80 EUR\n  Assets:Bank -100 USD @ 0.8 EUR\n  Assets:Bank -2 USD",
            "81.8",
        ),
        (
            "  Assets:B 80 EUR @@ 100 USD\n  Assets:B 85 EUR @@ 100 USD\n  Assets:Bank -202 USD",
            "166.8",
        ),
    ] {
        let src = funded()
            + &format!(
                "2024-01-02 * \"FX\"\n{rows}\n  Expenses:Fees 2 USD\n2024-01-02 price USD 0.9 EUR\n"
            );
        let r = report(
            &src,
            &[PERIOD, &["--fee", "Expenses:Fees", "--treatment", "gross"]].concat(),
        );
        exact(&r, "deposits", deposit);
        exact(&r, "net_profit", "-1.8");
        exact(&r, "fees", "1.8");
        exact(&r, "profit", "0");
        exact(&r, "twr", "0");
    }
}

#[test]
fn prior_settlement_does_not_block_known_opening_units() {
    let src = funded()
        + r#"2023-12-15 * "Mixed fills"
  Assets:B 80 EUR @@ 100 USD
  Assets:B 85 EUR @@ 100 USD
  Assets:Bank -202 USD
  Assets:B 2 USD
2023-12-16 * "Withdraw remaining dollars"
  Assets:B -2 USD
  Assets:Bank 2 USD
"#;
    let r = report(&src, PERIOD);
    exact(&r, "opening", "265");
    exact(&r, "closing", "265");
    exact(&r, "twr", "0");
    assert!(
        run(&src, &["-i", "Assets:B", "--period", "2023"], "json", false)
            .contains("ambiguous exchange settlement")
    );
}

#[test]
fn filtered_sales_reconcile_shared_gains_or_reject_ambiguity() {
    let src = BOOK.to_owned()
        + r#"2023-12-01 * "Earlier purchase"
  Assets:B 1 XYZ {100 EUR}
  Assets:B 1 ABC {100 EUR}
  Assets:Bank -200 EUR
2023-12-31 price XYZ 100 EUR
2023-12-31 price ABC 100 EUR
2024-01-02 * "Sale"
  Assets:B -1 XYZ {100 EUR} @ 120 EUR
  Assets:B -1 ABC {100 EUR} @ 160 EUR
  Assets:Bank 280 EUR
  Income:Gain -80 EUR
"#;
    let combined = [PERIOD, &["--gain", "Income:Gain"]].concat();
    exact(&report(&src, &combined), "profit", "80");
    for (symbol, profit, proceeds) in [("XYZ", "20", "120"), ("ABC", "60", "160")] {
        let opts = [combined.as_slice(), &["--security", symbol]].concat();
        for source in [
            src.clone(),
            src.replace(
                "  Income:Gain -80 EUR",
                "  Income:Gain -20 EUR\n  Income:Gain -60 EUR",
            ),
        ] {
            let r = report(&source, &opts);
            exact(&r, "profit", profit);
            exact(&r, "withdrawals", proceeds);
            exact(&r, "realized_gains", profit);
        }
        let err = run(&src.replace(" @ 120 EUR", ""), &opts, "json", false);
        assert!(err.contains("ambiguous gain"));
    }
}

#[test]
fn overlapping_groups_keep_diagnostics_in_every_saved_row() {
    let src = funded().replace("open Assets:B\n", "open Assets:B\n  returns-group: \"Parent\"\n2023-01-01 open Assets:B:Sub\n  returns-group: \"Child\"\n").replace("Assets:B 100","Assets:B:Sub 100");
    let opts = [PERIOD, &["--by-group"]].concat();
    let rows = report(&src, &opts);
    assert_eq!(rows.as_array().unwrap().len(), 3);
    for row in rows.as_array().unwrap() {
        let r = &row["report"];
        assert!(r["warnings"].to_string().contains("overlap by prefix"));
        assert_eq!(r["request"]["grouped"], true);
        exact(r, "closing", "100");
    }
    assert_eq!(rows, report(&src, &opts));
    assert_ne!(
        rows[0]["report"]["report_id"],
        report(&src, PERIOD)["report_id"]
    );
}

#[test]
fn fee_included_in_foreign_trade_uses_the_execution_rate() {
    let src = funded()
        + r#"2024-01-02 * "Buy"
  Assets:B -81.6 EUR @ 1.25 USD
  Assets:Bank 1 XYZ {100 USD}
  Expenses:Fees 2 USD
2024-01-02 price USD 0.9 EUR
"#;
    let r = report(
        &src,
        &[PERIOD, &["--fee", "Expenses:Fees", "--treatment", "gross"]].concat(),
    );
    exact(&r, "fees", "1.6");
    exact(&r, "withdrawals", "80");
    exact(&r, "profit", "0");
    exact(&r, "twr", "0");
    let direct = funded()
        + r#"2024-01-02 * "Buy"
  Assets:Bank -80 EUR @ 1.25 USD
  Assets:B 1 XYZ {100 USD}
2024-01-02 price XYZ 100 USD
2024-01-02 price USD 0.9 EUR
"#;
    let r = report(&direct, PERIOD);
    exact(&r, "deposits", "80");
    exact(&r, "closing", "190");
}

#[test]
fn priced_sales_reconcile_per_symbol_even_if_the_booked_gain_is_zero() {
    let pair = BOOK.to_owned()
        + r#"2023-12-01 * "Earlier purchase"
  Assets:B 1 XYZ {100 EUR}
  Assets:B 1 ABC {100 EUR}
  Assets:Bank -200 EUR
2023-12-31 price XYZ 100 EUR
2023-12-31 price ABC 100 EUR
2024-12-30 * "Sell"
  Assets:B -1 XYZ {100 EUR} @ 120 EUR
  Assets:B -1 ABC {100 EUR} @ 80 EUR
  Assets:Bank 200 EUR
"#;
    let triple = pair
        .replace(
            "  Assets:Bank -200 EUR",
            "  Assets:B 1 DEF {100 EUR}\n  Assets:Bank -300 EUR",
        )
        .replace(
            "  Assets:Bank 200 EUR",
            "  Assets:B -1 DEF {100 EUR} @ 150 EUR\n  Assets:Bank 350 EUR",
        )
        .replace("2024-12-30", "2023-12-31 price DEF 100 EUR\n2024-12-30");
    for (book, rows) in [
        (&pair, ""),
        (&pair, "  Income:Gain 0 EUR\n"),
        (&pair, "  Income:Gain 20 EUR\n  Income:Gain -20 EUR\n"),
        (&triple, "  Income:Gain -50 EUR\n"),
        (
            &triple,
            "  Income:Gain -20 EUR\n  Income:Gain -50 EUR\n  Income:Gain 20 EUR\n",
        ),
    ] {
        let src = format!("{book}{rows}");
        let args = [
            "-i",
            "Assets:B",
            "--period",
            "ytd",
            "--end",
            "2024-12-30",
            "--gain",
            "Income:Gain",
        ];
        exact(
            &report(&src, &args),
            "profit",
            if src.contains("DEF") { "50" } else { "0" },
        );
        for (symbol, profit, proceeds, rate) in [
            ("XYZ", "20", "120", "0.2"),
            ("ABC", "-20", "80", "-0.2"),
            ("DEF", "50", "150", "0.5"),
        ] {
            if !src.contains(symbol) {
                continue;
            }
            let v = report(&src, &[&args[..], &["--security", symbol]].concat());
            exact(&v, "profit", profit);
            exact(&v, "withdrawals", proceeds);
            exact(&v, "realized_gains", profit);
            exact(&v, "twr", rate);
            assert!((v["xirr"].as_f64().unwrap() - rate.parse::<f64>().unwrap()).abs() < 1e-10);
            if rows.is_empty() {
                assert!(
                    v["entries"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry["kind"] == "derived-gain"
                            && entry["account"] == "Assets:B")
                );
            }
        }
    }
}

#[test]
fn matching_gain_and_fee_are_not_an_in_kind_movement() {
    let src = funded()
        + r#"2023-12-10 * "Purchase"
  Assets:Bank 1 XYZ {100 USD}
  Assets:Bank -100 USD
2024-01-02 * "Sale"
  Assets:B 80 EUR @@ 100 USD
  Income:Gain -5 USD
  Assets:Bank -1 XYZ {100 USD} @ 105 USD
  Expenses:Fees 5 USD
"#;
    for quote in ["", "2024-01-02 price USD 0.9 EUR\n"] {
        let v = report(
            &format!("{src}{quote}"),
            &[
                PERIOD,
                &[
                    "--gain",
                    "Income:Gain",
                    "--fee",
                    "Expenses:Fees",
                    "--treatment",
                    "gross",
                ],
            ]
            .concat(),
        );
        exact(&v, "deposits", "84");
        exact(&v, "fees", "4");
        exact(&v, "profit", "0");
        exact(&v, "twr", "0");
    }
}

#[test]
fn execution_rate_for_costs_is_independent_of_selected_holdings() {
    for trade in [
        "  Assets:B -81.6 EUR @ 1.25 USD\n  Assets:B 1 XYZ {100 USD}",
        "  Assets:B 78.4 EUR @ 1.25 USD\n  Assets:B -1 XYZ {100 USD} @ 100 USD",
    ] {
        let src = funded()
            + &format!(
                r#"2023-12-10 * "Purchase"
  Assets:B 1 XYZ {{100 USD}}
  Assets:Bank -100 USD
2023-12-31 price XYZ 100 USD
2023-12-31 price USD 0.9 EUR
2024-01-02 price USD 0.9 EUR
2024-01-02 price XYZ 100 USD
2024-01-02 * "Trade"
{trade}
  Expenses:Fees 2 USD
"#
            );
        for filter in [&[][..], &["--security", "EUR"], &["--security", "XYZ"]] {
            let v = report(
                &src,
                &[
                    PERIOD,
                    &["--fee", "Expenses:Fees", "--treatment", "gross"],
                    filter,
                ]
                .concat(),
            );
            exact(&v, "fees", "1.6");
            exact(
                &v,
                "profit",
                if filter.contains(&"EUR") {
                    "0"
                } else if trade.contains("-81.6") {
                    "10"
                } else {
                    "-10"
                },
            );
        }
    }
}

#[test]
fn no_basis_transfer_uses_market_value_despite_matching_annotations() {
    for annotation in ["", " @ 100 EUR", " @@ 100 EUR"] {
        let src = BOOK.to_owned()
            + &format!(
                r#"2023-01-01 open Equity:Seed
2023-12-01 * "Earlier deposit"
  Assets:Bank 2 BTC
  Equity:Seed -2 BTC
2023-12-31 price BTC 100 EUR
2024-01-02 * "In kind"
  Assets:Bank -1 BTC{annotation}
  Assets:B 1 BTC{annotation}
2024-01-02 price BTC 130 EUR
"#
            );
        let recipient = report(&src, PERIOD);
        exact(&recipient, "deposits", "130");
        exact(&recipient, "profit", "0");
        for (account, withdrawal) in [("Assets:Bank", "130"), ("Assets", "0")] {
            let v = report(
                &src,
                &["-i", account, "--period", "ytd", "--end", "2024-01-02"],
            );
            exact(&v, "withdrawals", withdrawal);
            exact(&v, "profit", "60");
        }
    }
}

#[test]
fn separate_fee_and_tax_payments_do_not_inflate_fx_principal() {
    for funding in [
        "  Assets:Bank -103 USD",
        "  Assets:Bank -100 USD\n  Assets:Bank -3 USD",
        "  Assets:Bank -2 USD\n  Assets:Bank -100 USD\n  Assets:Bank -1 USD",
    ] {
        let src = funded()
            + &format!(
                r#"2023-01-01 open Expenses:Tax
2024-01-02 * "FX"
  Assets:B 80 EUR @ 1.25 USD
{funding}
  Expenses:Fees 1 USD
  Expenses:Tax 2 USD
2024-01-02 price USD 0.9 EUR
"#
            );
        let v = report(
            &src,
            &[
                PERIOD,
                &[
                    "--fee",
                    "Expenses:Fees",
                    "--tax",
                    "Expenses:Tax",
                    "--treatment",
                    "gross",
                ],
            ]
            .concat(),
        );
        for (key, n) in [
            ("deposits", "82.7"),
            ("fees", "0.9"),
            ("taxes", "1.8"),
            ("profit", "0"),
            ("twr", "0"),
        ] {
            exact(&v, key, n);
        }
    }
}

#[test]
fn validation_warning_survives_grouped_json_and_is_emitted_once() {
    let src = stock().replace(
        "open Assets:B\n",
        "open Assets:B\n  returns-group: \"Broker\"\n",
    ) + r#"2024-01-02 * "Sale"
  Assets:B -1 XYZ {100 EUR} @ 120 EUR
  Assets:Bank 110 EUR
  Income:Gain -10 EUR
"#;
    let args = [PERIOD, &["--gain", "Income:Gain", "--by-group"]].concat();
    let out = execute(&src, &args, "json", true);
    assert_eq!(
        String::from_utf8_lossy(&out.stderr)
            .matches("E3005")
            .count(),
        1
    );
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows, report(&src, &args));
    for r in rows.as_array().unwrap() {
        assert!(r["report"]["warnings"].to_string().contains("E3005"));
    }
}

#[test]
fn one_conversion_for_multiple_purchases_uses_the_same_rate_for_excluded_trades() {
    let src = funded()
        + r#"2024-01-02 * "Basket"
  Assets:Bank -160 EUR @@ 200 USD
  Assets:B 1 XYZ {100 USD}
  Assets:B 1 ABC {100 USD}
2024-01-02 price XYZ 100 USD
2024-01-02 price ABC 100 USD
2024-01-02 price USD 0.9 EUR
"#;
    for symbol in ["XYZ", "ABC"] {
        let v = report(&src, &[PERIOD, &["--security", symbol]].concat());
        exact(&v, "deposits", "80");
        exact(&v, "profit", "10");
    }
}

#[test]
fn separate_charge_on_a_converted_purchase_retains_its_own_currency() {
    let src = funded()
        + r#"2024-01-02 * "Trade"
  Assets:Bank -80 EUR @@ 100 USD
  Assets:B 1 XYZ {100 USD}
  Assets:Bank -2 USD
  Expenses:Fees 2 USD
2024-01-02 price XYZ 100 USD
2024-01-02 price USD 0.9 EUR
"#;
    let v = report(
        &src,
        &[PERIOD, &["--fee", "Expenses:Fees", "--treatment", "gross"]].concat(),
    );
    exact(&v, "fees", "1.8");
    exact(&v, "deposits", "81.8");
    exact(&v, "profit", "10");
}

#[test]
fn split_fx_uses_each_accounts_actual_fill_without_a_quote() {
    let src = BOOK.to_owned()
        + r#"2023-01-01 open Assets:C
2024-01-01 * "Conversion"
  Assets:B 80 EUR @ 1.25 USD
  Assets:C 85 EUR @@ 100 USD
  Assets:Bank -200 USD
"#;
    for quote in ["", "2024-01-01 price USD 0.9 EUR\n"] {
        for (selection, amount) in [
            (&["-i", "Assets:B"][..], "80"),
            (&["-i", "Assets:C"], "85"),
            (&["-i", "Assets:B", "-i", "Assets:C"], "165"),
        ] {
            let v = report(
                &format!("{src}{quote}"),
                &[selection, &["--period", "2024"]].concat(),
            );
            exact(&v, "deposits", amount);
            exact(&v, "profit", "0");
            exact(&v, "twr", "0");
            assert_eq!(v["xirr"], 0.0);
        }
    }
}

#[test]
fn equal_gains_follow_their_accounts_and_never_row_order() {
    let src = r#"2023-01-01 open Assets:B
  returns-group: "B"
2023-01-01 open Assets:C
  returns-group: "C"
2023-01-01 open Income:Gain:B
  returns-group: "B"
2023-01-01 open Income:Gain:C
  returns-group: "C"
2023-01-01 open Assets:Bank
2023-12-01 * "Purchase"
  Assets:B 1 XYZ {100 EUR}
  Assets:C 1 ABC {100 EUR}
  Assets:Bank -200 EUR
2023-12-31 price XYZ 100 EUR
2023-12-31 price ABC 100 EUR
2024-12-30 * "Sell"
  Assets:B -1 XYZ {100 EUR} @ 120 EUR
  Assets:C -1 ABC {100 EUR} @ 120 EUR
  Assets:Bank 240 EUR
"#;
    let args = [
        "-i",
        "Assets:B",
        "-i",
        "Assets:C",
        "--end",
        "2024-12-30",
        "--period",
        "ytd",
        "--gain",
        "Income:Gain",
    ];
    for (a, b) in [("B", "C"), ("C", "B")] {
        let book = format!("{src}  Income:Gain:{a} -20 EUR\n  Income:Gain:{b} -20 EUR\n");
        let groups = report(&book, &[&args[..], &["--by-group"]].concat());
        assert_eq!(groups.as_array().unwrap().len(), 3);
        for row in groups.as_array().unwrap() {
            let v = &row["report"];
            exact(
                v,
                "profit",
                if row["group"] == "TOTAL" { "40" } else { "20" },
            );
            exact(v, "twr", "0.2");
            assert_eq!(v["xirr"], 0.2);
        }
        let partial = book.replace("  returns-group: \"C\"\n", "");
        let reversed = partial.replace(
            "  Assets:B -1 XYZ {100 EUR} @ 120 EUR\n  Assets:C -1 ABC {100 EUR} @ 120 EUR",
            "  Assets:C -1 ABC {100 EUR} @ 120 EUR\n  Assets:B -1 XYZ {100 EUR} @ 120 EUR",
        );
        for journal in [partial, reversed] {
            let v = report(&journal, &[&args[..], &["--security", "XYZ"]].concat());
            exact(&v, "profit", "20");
            exact(&v, "twr", "0.2");
            assert_eq!(v["xirr"], 0.2);
        }
        let no_tags = book
            .replace("  returns-group: \"B\"\n", "")
            .replace("  returns-group: \"C\"\n", "");
        assert!(
            run(
                &no_tags,
                &[&args[..], &["--security", "XYZ"]].concat(),
                "json",
                false
            )
            .contains("ambiguous gain")
        );
        exact(&report(&no_tags, &args), "profit", "40");
    }
}

#[test]
fn offsetting_gains_preserve_the_origin_on_both_sides_of_the_boundary() {
    let src = BOOK.replace(
        "open Assets:B\n",
        "open Assets:B\n  returns-group: \"Broker\"\n",
    ) + r#"2023-12-01 * "Buy"
  Assets:B 1 XYZ {100 EUR}
  Assets:B 1 ABC {100 EUR}
  Assets:Bank -200 EUR
2023-12-31 price XYZ 100 EUR
2023-12-31 price ABC 100 EUR
2024-12-30 * "Sell"
  Assets:B -1 XYZ {100 EUR} @ 120 EUR
  Assets:B -1 ABC {100 EUR} @ 80 EUR
  Assets:Bank 200 EUR
"#;
    let args = [
        "-i",
        "Assets:B",
        "--period",
        "ytd",
        "--end",
        "2024-12-30",
        "--gain",
        "Income:Gain",
        "--security",
        "XYZ",
    ];
    for posting in [
        "",
        "  Income:Gain 0 EUR\n",
        "  Income:Gain 20 EUR\n  Income:Gain -20 EUR\n",
    ] {
        let book = format!("{src}{posting}");
        let rows = report(&book, &[&args[..], &["--by-group"]].concat());
        assert_eq!(rows.as_array().unwrap().len(), 2);
        for row in rows.as_array().unwrap() {
            let r = &row["report"];
            exact(r, "profit", "20");
            exact(r, "twr", "0.2");
            assert_eq!(r["xirr"], 0.2);
            let derived = posting.lines().count() < 2;
            exact(r, "derived_gains", if derived { "20" } else { "0" });
            let sources = r["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|e| e["derived_from"].as_u64())
                .collect::<Vec<_>>();
            assert_eq!(sources, if derived { vec![0, 1] } else { vec![] });
        }
    }
    let csv = run(&src, &args, "csv", true);
    assert!(csv.contains("Booked realized gains,0"));
    assert!(csv.contains("Derived realized gains,20"));
    let text = run(&src, &args, "text", true);
    assert!(
        text.lines()
            .any(|l| l.contains("Derived realized gains") && l.contains("20 EUR"))
    );
}

#[test]
fn principal_with_same_currency_network_charge_stays_in_kind() {
    for price in ["", " @ 100 EUR", " @@ 100 EUR"] {
        let src = BOOK.to_owned()
            + &format!(
                r#"2023-01-01 open Equity:Seed
2023-12-01 * "Deposit"
  Assets:Bank 2 BTC
  Equity:Seed -2 BTC
2023-12-31 price BTC 100 EUR
2024-01-02 * "Move"
  Assets:Bank -1 BTC{price}
  Assets:B 1 BTC{price}
  Assets:Bank -0.01 BTC
  Expenses:Fees 0.01 BTC
2024-01-02 price BTC 130 EUR
"#
            );
        for fee in [&[][..], &["--fee", "Expenses:Fees"]] {
            let v = report(&src, &[PERIOD, fee].concat());
            exact(&v, "deposits", "130");
            exact(&v, "profit", "0");
            exact(&v, "fees", "0");
        }
        for (account, withdrawals) in [("Assets:Bank", "130"), ("Assets", "0")] {
            let v = report(
                &src,
                &[
                    "-i",
                    account,
                    "--period",
                    "ytd",
                    "--end",
                    "2024-01-02",
                    "--fee",
                    "Expenses:Fees",
                ],
            );
            exact(&v, "fees", "1.3");
            exact(&v, "profit", "58.7");
            exact(&v, "withdrawals", withdrawals);
        }
    }
}

#[test]
fn split_funding_and_withheld_costs_are_resolved_per_charge() {
    for payer in ["Assets:B", "Assets:Bank"] {
        let src = funded()
            + &format!(
                r#"2023-01-01 open Expenses:Tax
2023-12-05 * "USD funding"
  Assets:B 3 USD
  Assets:Bank -3 USD
2023-12-10 * "Purchase"
  Assets:Bank 1 XYZ {{100 USD}}
  Assets:Bank -100 USD
2023-12-31 price USD 0.9 EUR
2024-01-02 * "Sale"
  Assets:Bank -1 XYZ {{100 USD}} @ 120 USD
  Assets:B 94.4 EUR @@ 118 USD
  {payer} -3 USD
  Expenses:Fees 2 USD
  Expenses:Tax 3 USD
  Income:Gain -20 USD
2024-01-02 price USD 0.9 EUR
"#
            );
        for (treatment, profit) in [("gross", "0"), ("pre-tax", "-1.6"), ("net", "-4.3")] {
            let v = report(
                &src,
                &[
                    PERIOD,
                    &[
                        "--gain",
                        "Income:Gain",
                        "--fee",
                        "Expenses:Fees",
                        "--tax",
                        "Expenses:Tax",
                        "--treatment",
                        treatment,
                    ],
                ]
                .concat(),
            );
            exact(&v, "fees", "1.6");
            exact(&v, "taxes", "2.7");
            exact(&v, "profit", profit);
            exact(
                &v,
                "deposits",
                if payer == "Assets:B" { "96" } else { "98.7" },
            );
        }
    }
}

#[test]
fn exchange_pools_do_not_reuse_converted_charges() {
    for unit in ["CHF", "ZAR"] {
        let src = funded()
            + &format!(
                r#"2023-12-10 * "USD"
  Assets:B 100 USD
  Assets:Bank -100 USD
2023-12-31 price USD 1 EUR
2024-01-02 * "Two conversions"
  Assets:B -81.6 USD @ 1.25 {unit}
  Assets:Bank 1 XYZ {{100 {unit}}}
  Expenses:Fees 2 {unit}
  Assets:B 10 EUR @@ 12 USD
  Assets:Bank -12 USD
2024-01-02 price USD 1 EUR
"#
            );
        let v = report(
            &src,
            &[PERIOD, &["--fee", "Expenses:Fees", "--treatment", "gross"]].concat(),
        );
        exact(&v, "profit", "0");
        exact(&v, "fees", "1.6");
        exact(&v, "withdrawals", "70");
    }
}

#[test]
fn allocation_ambiguity_is_local_to_the_affected_currency() {
    let src = BOOK.to_owned()
        + r#"2023-12-01 * "Earlier deposit"
  Assets:B 1 XYZ {100 EUR}
  Assets:B 1 ABC {100 USD}
  Assets:B 1 DEF {100 USD}
  Assets:Bank -200 USD
  Assets:Bank -100 EUR
2023-12-31 price XYZ 100 EUR
2023-12-31 price ABC 100 USD
2023-12-31 price DEF 100 USD
2023-12-31 price USD 1 EUR
2024-01-02 price USD 1 EUR
2024-01-02 * "Sales"
  Assets:B -1 XYZ {100 EUR} @ 120 EUR
  Income:Gain -20 EUR
  Assets:Bank 120 EUR
  Assets:B -1 ABC {100 USD}
  Assets:B -1 DEF {100 USD}
  Income:Gain -30 USD
  Assets:Bank 230 USD
"#;
    let args = [PERIOD, &["--gain", "Income:Gain"]].concat();
    for (symbols, gain) in [
        (&["--security", "XYZ"][..], "20"),
        (&["--security", "ABC", "--security", "DEF"], "30"),
        (&[], "50"),
    ] {
        let v = report(&src, &[&args[..], symbols].concat());
        exact(&v, "profit", gain);
        exact(&v, "realized_gains", gain);
    }
    assert!(
        run(
            &src,
            &[&args[..], &["--security", "ABC"]].concat(),
            "json",
            false
        )
        .contains("ambiguous gain")
    );
}

#[test]
fn line_breaks_in_the_paying_account_do_not_change_exchange_funding() {
    for amounts in [&[103][..], &[52, 51], &[100, 1, 2], &[1, 2, 100]] {
        let payments = amounts
            .iter()
            .map(|n| format!("  Assets:Bank -{n} USD"))
            .collect::<Vec<_>>()
            .join("\n");
        let src = funded()
            + &format!(
                "2024-01-02 * \"Exchange\"\n  Assets:B 80 EUR @ 1.25 USD\n{payments}\n  Expenses:Fees 3 USD\n2024-01-02 price USD 0.9 EUR\n"
            );
        let v = report(
            &src,
            &[PERIOD, &["--fee", "Expenses:Fees", "--treatment", "gross"]].concat(),
        );
        exact(&v, "deposits", "82.7");
        exact(&v, "fees", "2.7");
        exact(&v, "profit", "0");
    }
}

#[test]
fn quote_evidence_preserves_the_original_moment_and_direction() {
    for moment in [
        "2024-01-02",
        "2024-01-02T18:15:03Z",
        "2024-01-02T18:15:03.123456789Z",
    ] {
        let src = funded().replace("EUR", "USD")
            + &format!(
                "2023-12-31 price USD 1 EUR\n{moment} price EUR 2 USD\n  source: \"Feed A\"\n"
            );
        let v = report(&src, PERIOD);
        exact(&v, "closing", "50");
        let q = v["quotes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|q| q["observed"] == "2024-01-02")
            .unwrap();
        assert_eq!(q["inverse"], true);
        assert_eq!(q["source_moment"], moment);
        assert!(q["source_index"].is_number());
        assert_eq!(q["source"], "Feed A");
    }
}

#[test]
fn partial_fx_keeps_the_unconverted_cash_at_market() {
    for lines in [
        "  Assets:B 80 EUR @@ 100 USD\n  Assets:B 20 USD",
        "  Assets:B 120 USD\n  Assets:B -100 USD @@ 80 EUR\n  Assets:B 80 EUR",
        "  Assets:B 120 USD\n  Assets:B -100 USD @@ 80 EUR\n  Assets:B 30 EUR\n  Assets:B 50 EUR",
        "  Assets:B 120 USD\n  Assets:B -50 USD @@ 40 EUR\n  Assets:B -50 USD @@ 40 EUR\n  Assets:B 40 EUR\n  Assets:B 40 EUR",
        "  Assets:B 20 USD\n  Assets:B 40 EUR @@ 55 USD\n  Assets:B 40 EUR @@ 45 USD",
    ] {
        let src = stock().replace("EUR", "USD")
            + &format!(
                r#"2023-12-31 price USD 1 EUR
2024-01-02 price USD 0.9 EUR
2024-01-02 * "Partial exchange"
  Assets:B -1 XYZ {{100 USD}} @ 120 USD
{lines}
  Income:Gain -20 USD
"#
            );
        let args = [
            "-i",
            "Assets:B",
            "--period",
            "ytd",
            "--end",
            "2024-12-30",
            "--gain",
            "Income:Gain",
        ];
        let cash = [args.as_slice(), &["--security", "USD", "--security", "EUR"]].concat();
        let v = report(&src, &cash);
        exact(&v, "deposits", "98");
        exact(&v, "profit", "0");
        exact(&v, "twr", "0");
        assert_eq!(v["xirr"], 0.0);
        let security = report(&src, &[args.as_slice(), &["--security", "XYZ"]].concat());
        exact(&security, "withdrawals", "98");
        exact(&security, "profit", "-2");
        exact(&security, "twr", "-0.02");
        exact(&report(&src, &args), "profit", "-2");
        for (symbol, payment) in [("USD", "18"), ("EUR", "80")] {
            let only = report(&src, &[args.as_slice(), &["--security", symbol]].concat());
            exact(&only, "deposits", payment);
            exact(&only, "profit", "0");
        }
        let fee = src
            .replace(
                "20 USD\n  Income:Gain",
                "18 USD\n  Expenses:Fees 2 USD\n  Income:Gain",
            )
            .replace(
                "  Assets:B 20 USD\n  Assets:B 40",
                "  Assets:B 18 USD\n  Expenses:Fees 2 USD\n  Assets:B 40",
            )
            .replace(
                "  Assets:B 120 USD\n  Assets:B -",
                "  Assets:B 118 USD\n  Expenses:Fees 2 USD\n  Assets:B -",
            );
        let v = report(
            &fee,
            &[
                cash.as_slice(),
                &["--fee", "Expenses:Fees", "--treatment", "gross"],
            ]
            .concat(),
        );
        exact(&v, "fees", "1.8");
        exact(&v, "deposits", "98");
        exact(&v, "profit", "0");
    }
}

#[test]
fn a_common_gain_follows_the_broker_that_sold_the_security() {
    let src = BOOK.replace(
        "open Assets:B\n",
        "open Assets:B\n  returns-group: \"B\"\n2023-01-01 open Assets:C\n  returns-group: \"C\"\n",
    ) + r#"2023-12-01 * "Earlier purchase"
  Assets:B 1 XYZ {100 EUR}
  Assets:C 1 ABC {100 EUR}
  Assets:Bank -200 EUR
2023-12-31 price XYZ 100 EUR
2023-12-31 price ABC 100 EUR
2024-12-30 * "Sell"
  Assets:B -1 XYZ {100 EUR} @ 120 EUR
  Assets:C -1 ABC {100 EUR} @ 120 EUR
  Assets:Bank 240 EUR
  Income:Gain -40 EUR
"#;
    let args = [
        "-i",
        "Assets:B",
        "-i",
        "Assets:C",
        "--period",
        "ytd",
        "--end",
        "2024-12-30",
        "--by-group",
        "--gain",
        "Income:Gain",
    ];
    for (book, derived) in [
        (&src, true),
        (
            &src.replace("-40 EUR", "-20 EUR\n  Income:Gain -20 EUR"),
            false,
        ),
    ] {
        let r = report(book, &args);
        assert_eq!(r.as_array().unwrap().len(), 3);
        for row in r.as_array().unwrap() {
            let v = &row["report"];
            let n = if row["group"] == "TOTAL" { "40" } else { "20" };
            exact(v, "profit", n);
            exact(v, "realized_gains", n);
            exact(v, "derived_gains", if derived { n } else { "0" });
            exact(v, "twr", "0.2");
            assert_eq!(v["xirr"], 0.2);
        }
    }
}

#[test]
fn trace_the_sale_and_net_gain_posting_for_a_calculated_allocation() {
    let src = BOOK.to_owned()
        + r#"2023-12-01 * "Buy"
  Assets:B 1 XYZ {100 EUR}
  Assets:B 1 ABC {100 EUR}
  Assets:Bank -200 EUR
2023-12-31 price XYZ 100 EUR
2023-12-31 price ABC 100 EUR
2024-01-02 * "Sale"
  Assets:B -1 XYZ {100 EUR} @ 120 EUR
  Assets:B -1 ABC {100 EUR} @ 81 EUR
  Assets:Bank 201 EUR
  Income:Gain -1 EUR
"#;
    let args = [PERIOD, &["--gain", "Income:Gain", "--security", "XYZ"]].concat();
    let v = report(&src, &args);
    exact(&v, "realized_gains", "20");
    exact(&v, "derived_gains", "20");
    let rows: Vec<_> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e.get("derived_from").is_some())
        .collect();
    assert_eq!(rows.len(), 2);
    for (i, e) in rows.iter().enumerate() {
        assert_eq!(e["posting_index"], 3);
        assert_eq!(e["derived_from"], i);
        assert_eq!(e["related_postings"], serde_json::json!([i, 3]));
    }
    let csv = run(&src, &args, "csv", true);
    assert!(csv.contains("Booked realized gains,0"));
    assert!(csv.contains("Derived realized gains,20"));
}

#[test]
fn ordinary_transfer_charges_follow_the_actual_payer() {
    let start = BOOK.to_owned()
        + r#"2023-01-01 open Equity:Seed
2023-01-01 open Expenses:Tax
2023-12-01 * "Earlier deposit"
  Assets:Bank 2 BTC
  Equity:Seed -2 BTC
2023-12-31 price BTC 100 EUR
2024-01-02 price BTC 130 EUR
2024-01-02 * "Transfer"
  Assets:B 1 BTC
"#;
    for (payment, fee, tax) in [
        (
            "  Assets:Bank -1.01 BTC\n  Expenses:Fees 0.01 BTC",
            "1.3",
            "0",
        ),
        (
            "  Assets:Bank -1 BTC\n  Assets:Bank -0.01 BTC\n  Expenses:Fees 0.01 BTC",
            "1.3",
            "0",
        ),
        (
            "  Assets:Bank -1 BTC\n  Assets:Bank -1 EUR\n  Expenses:Fees 1 EUR",
            "1",
            "0",
        ),
        (
            "  Assets:Bank -1 BTC\n  Assets:Bank -0.01 BTC\n  Assets:Bank -0.01 BTC\n  Expenses:Fees 0.01 BTC\n  Expenses:Tax 0.01 BTC",
            "1.3",
            "1.3",
        ),
        (
            "  Assets:Bank -1.02 BTC\n  Expenses:Fees 0.01 BTC\n  Expenses:Tax 0.01 BTC",
            "1.3",
            "1.3",
        ),
    ] {
        let src = format!("{start}{payment}\n");
        let opts = [
            "--fee",
            "Expenses:Fees",
            "--tax",
            "Expenses:Tax",
            "--period",
            "ytd",
            "--end",
            "2024-01-02",
        ];
        for (account, withdrawal) in [("Assets:B", "0"), ("Assets:Bank", "130"), ("Assets", "0")] {
            let v = report(&src, &[&opts[..], &["-i", account]].concat());
            exact(&v, "withdrawals", withdrawal);
            if account == "Assets:B" {
                for key in ["fees", "taxes", "profit", "twr"] {
                    exact(&v, key, "0");
                }
                exact(&v, "deposits", "130");
            } else {
                exact(&v, "fees", fee);
                exact(&v, "taxes", tax);
            }
        }
    }
    let src = start + "  Assets:Bank -1 BTC\n  Assets:B -0.01 BTC\n  Expenses:Fees 0.01 BTC\n";
    let args = [PERIOD, &["--fee", "Expenses:Fees"]].concat();
    exact(&report(&src, &args), "fees", "1.3");
    let payer = report(
        &src,
        &[
            "-i",
            "Assets:Bank",
            "--fee",
            "Expenses:Fees",
            "--period",
            "ytd",
            "--end",
            "2024-01-02",
        ],
    );
    exact(&payer, "fees", "0");
    exact(&payer, "withdrawals", "130");
}

#[test]
fn purchase_fx_uses_booked_cost_over_an_indicative_annotation() {
    for annotation in ["", " @ 120 USD", " @@ 80 USD"] {
        let src = BOOK.to_owned()
            + &format!(
                r#"2024-01-01 * "Buy"
  Assets:B 1 XYZ {{100 USD}}{annotation}
  Assets:Bank -100 USD
2024-01-01 price XYZ 100 USD
2024-01-01 price USD 1 EUR
2024-01-02 price USD 0.8 EUR
"#
            );
        let v = report(&src, PERIOD);
        exact(&v, "profit", "-20");
        exact(&v, "fx", "-20");
        exact(&v, "market_change", "0");
        assert_eq!(v["entries"][0]["consideration"]["number"], "100");
        assert_eq!(v["local_gains"]["XYZ"], "0");
    }
}

#[test]
fn charge_partitions_require_a_unique_allocation_across_all_rows() {
    let start = BOOK.to_owned()
        + r#"2023-01-01 open Expenses:Tax
2024-01-02 price XYZ 100 USD
2024-01-02 price USD 0.9 EUR
2024-01-02 * "Buy"
  Assets:B 1 XYZ {100 USD}
  Assets:Bank -82.4 EUR @@ 103 USD
"#;
    let args = [
        PERIOD,
        &[
            "--fee",
            "Expenses:Fees",
            "--tax",
            "Expenses:Tax",
            "--treatment",
            "pre-tax",
        ],
    ]
    .concat();
    for fees in [
        "  Expenses:Fees 1 USD\n  Expenses:Fees 2 USD",
        "  Expenses:Fees 3 USD",
    ] {
        let v = report(
            &format!(
                "{start}  Assets:Bank -12 USD\n  Expenses:Tax 4 USD\n{fees}\n  Expenses:Tax 8 USD\n"
            ),
            &args,
        );
        exact(&v, "fees", "2.4");
        exact(&v, "taxes", "10.8");
        exact(&v, "profit", "7.6");
        for e in v["entries"].as_array().unwrap() {
            if e["kind"] == "fee" {
                assert_eq!(e["related_postings"], serde_json::json!([1]));
            }
            if e["kind"] == "tax" {
                assert_eq!(e["related_postings"], serde_json::json!([2]));
            }
        }
    }
    for taxes in [
        "  Expenses:Tax 1 USD\n  Expenses:Tax 2 USD",
        "  Expenses:Tax 3 USD",
    ] {
        let b = format!(
            "{start}  Assets:Bank -7 USD\n  Expenses:Fees 3 USD\n{taxes}\n  Expenses:Tax 4 USD\n"
        );
        assert!(run(&b, &args, "json", false).contains("ambiguous fee funding"));
    }
}

#[test]
fn one_payment_can_settle_multiple_destination_currencies() {
    for lines in [
        "  Assets:B 80 EUR @@ 100 USD\n  Assets:C 70 GBP @@ 100 USD\n  Assets:Bank -200 USD",
        "  Assets:Bank -100 USD\n  Assets:C 70 GBP @@ 100 USD\n  Assets:Bank -100 USD\n  Assets:B 80 EUR @@ 100 USD",
        "  Assets:Bank -100 USD @@ 80 EUR\n  Assets:Bank -100 USD @@ 70 GBP\n  Assets:B 80 EUR\n  Assets:C 70 GBP",
    ] {
        let src = BOOK.to_owned()
            + &format!("2023-01-01 open Assets:C\n2024-01-02 * \"Exchange\"\n{lines}\n");
        let v = report(&src, PERIOD);
        exact(&v, "deposits", "80");
        exact(&v, "profit", "0");
        let priced = src + "2024-01-02 price GBP 1.21 EUR\n";
        let both = report(&priced, &[PERIOD, &["-i", "Assets:C"]].concat());
        exact(&both, "deposits", "164.7");
        exact(&both, "closing", "164.7");
        if lines.contains("Assets:Bank -100 USD\n") {
            let pooled: Vec<_> = both["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|e| e["payments"].as_array())
                .flatten()
                .collect();
            assert_eq!(pooled.len(), 4);
            assert!(
                pooled
                    .iter()
                    .all(|payment| payment["evidence"] == "proportional")
            );
        }
        exact(&both, "profit", "0");
        exact(&both, "twr", "0");
    }
}

#[test]
fn an_investment_under_a_fee_prefix_is_a_payer_in_analysis_too() {
    let book = BOOK.to_owned()
        + r#"2023-01-01 open Expenses:Fees:Pay
2023-12-01 * "Earlier deposit"
  Expenses:Fees:Pay 100 USD
  Assets:Bank -100 USD
2023-12-31 price USD 0.9 EUR
2024-01-02 * "Trade"
  Assets:B 80 EUR @@ 100 USD
  Expenses:Fees:Pay -100 USD
"#;
    for opts in [&[][..], &["--fee", "Expenses:Fees"]] {
        let v = report(
            &book,
            &[PERIOD, &["-i", "Expenses:Fees:Pay"], opts].concat(),
        );
        exact(&v, "profit", "-10");
        exact(&v, "fees", "0");
        exact(&v, "deposits", "0");
        exact(&v, "withdrawals", "0");
    }
}

#[test]
fn break_even_cash_is_independent_of_gain_and_price_annotations() {
    for price in ["", " @ 100 USD"] {
        for gain in ["", "  Income:Gain 0 USD\n"] {
            let book = stock().replace("EUR", "USD")
                + &format!(
                    r#"2023-12-31 price USD 1 EUR
2024-01-02 price USD 0.9 EUR
2024-01-02 * "Sell at cost"
  Assets:B -1 XYZ {{100 USD}}{price}
  Assets:B 64 EUR @@ 80 USD
  Assets:B 20 USD
{gain}"#
                );
            let args = [
                PERIOD,
                &[
                    "--gain",
                    "Income:Gain",
                    "--security",
                    "EUR",
                    "--security",
                    "USD",
                ],
            ]
            .concat();
            let v = report(&book, &args);
            exact(&v, "deposits", "82");
            exact(&v, "profit", "0");
            exact(&v, "twr", "0");
            let two=book.replace("  Assets:Bank -100 USD","  Assets:B 1 ABC {100 USD}\n  Assets:Bank -200 USD")
                .replace("  Assets:B 64 EUR @@ 80 USD\n  Assets:B 20 USD",
                    "  Assets:B -1 ABC {100 USD} @ 100 USD\n  Assets:B 128 EUR @@ 160 USD\n  Assets:B 40 USD");
            let both = report(&two, &args);
            exact(&both, "deposits", "164");
            exact(&both, "profit", "0");
        }
    }
}

#[test]
fn shared_transfer_charge_follows_the_sending_group() {
    let source = MOVE
        .replace(
            "open Assets:B BTC \"FIFO\"",
            "open Assets:B BTC \"FIFO\"\n  returns-group: \"B\"",
        )
        .replace(
            "open Assets:D BTC \"FIFO\"",
            "open Assets:D BTC \"FIFO\"\n  returns-group: \"D\"",
        );
    for date in ["01", "02"] {
        let book = source.replace(
            "received: \"2024-01-01",
            &format!("received: \"2024-01-{date}"),
        );
        let rows = report(
            &book,
            &[
                "-i",
                "Assets",
                "--fee",
                "Expenses:Fees",
                "--by-group",
                "--period",
                "ytd",
                "--end",
                "2024-01-02",
            ],
        );
        let group = |name: &str| {
            &rows
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["group"] == name)
                .unwrap()["report"]
        };
        let sender = group("B");
        exact(sender, "fees", "11");
        exact(sender, "withdrawals", "110");
        exact(sender, "profit", "18");
        exact(sender, "twr", "0.14");
        exact(group("D"), "fees", "0");
        exact(group("TOTAL"), "fees", "11");
    }
}

#[test]
fn charge_payments_ignore_cancelling_cash_and_preserve_sources() {
    for extra in [
        "",
        "  Assets:D -3 USD\n  Assets:D 3 USD\n",
        "  Assets:Bank -2 USD\n  Assets:Bank 2 USD\n",
    ] {
        let book = BOOK.to_owned()
            + &format!(
                r#"2023-01-01 open Assets:C
2023-01-01 open Assets:D
2023-01-01 open Expenses:Tax
2024-01-02 * "Buy"
  Assets:B 1 XYZ {{100 USD}}
  Assets:Bank -80 EUR @@ 100 USD
  Assets:Bank -1 USD
  Assets:C -2 USD
{extra}  Expenses:Fees 1 USD
  Expenses:Tax 2 USD
2024-01-02 price XYZ 100 USD
2024-01-02 price USD 0.9 EUR
"#
            );
        let v = report(
            &book,
            &[
                PERIOD,
                &[
                    "-i",
                    "Assets:D",
                    "--fee",
                    "Expenses:Fees",
                    "--tax",
                    "Expenses:Tax",
                ],
            ]
            .concat(),
        );
        exact(&v, "deposits", "82.7");
        exact(&v, "profit", "7.3");
        for (kind, index, n) in [("fee", 2, "1"), ("tax", 3, "2")] {
            let row = v["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["kind"] == kind)
                .unwrap();
            assert_eq!(row["related_postings"], serde_json::json!([index]));
            let payment = &row["payments"][0];
            assert_eq!(payment["source_posting"], index);
            assert_eq!(payment["destination_posting"], row["posting_index"]);
            assert_eq!(payment["purpose"], kind);
            exact(&payment["paid"], "number", n);
            exact(payment, "rate", "1");
        }
    }
}

#[test]
fn same_account_repurchase_at_original_basis_restarts_exposure() {
    for price in ["", " @ 120 USD"] {
        let book = stock()
            .replace("EUR", "USD")
            .replace("price XYZ 100 USD", "price XYZ 150 USD")
            + &format!(
                r#"2023-12-31 price USD 1 EUR
2024-01-02 price USD 0.8 EUR
2024-01-02 price XYZ 100 USD
2024-01-02 * "Sell and replace"
  Assets:B -1 XYZ {{100 USD}}{price}
  Assets:B 1 XYZ {{100 USD}}
  Assets:Bank 20 USD
  Income:Gain -20 USD
2024-01-03 price USD 0.7 EUR
"#
            );
        let v = report(
            &book,
            &[
                "-i",
                "Assets:B",
                "--gain",
                "Income:Gain",
                "--period",
                "ytd",
                "--end",
                "2024-01-03",
            ],
        );
        exact(&v, "profit", "-64");
        exact(&v, "fx", "-40");
        exact(&v["local_gains"], "XYZ", "-30");
    }
}

#[test]
fn a_transfer_can_have_two_payers() {
    let book = BOOK.to_owned()
        + r#"2023-01-01 open Expenses:Tax
2023-01-01 open Equity:Seed
2023-12-01 * "Earlier deposits"
  Assets:B 2 BTC
  Assets:B 20 EUR
  Assets:Bank 20 EUR
  Equity:Seed -40 EUR
  Equity:Seed -2 BTC
2023-12-31 price BTC 100 EUR
2024-01-02 * "Transfer"
  Assets:B -1 BTC
  Assets:Bank 1 BTC
  Assets:B -2 EUR
  Expenses:Fees 2 EUR
  Assets:Bank -3 EUR
  Expenses:Tax 3 EUR
"#;
    let args = [
        "--fee",
        "Expenses:Fees",
        "--tax",
        "Expenses:Tax",
        "--period",
        "ytd",
        "--end",
        "2024-01-02",
    ];
    for (account, fee, tax, profit) in [
        ("Assets:B", "2", "0", "-2"),
        ("Assets:Bank", "0", "3", "-3"),
        ("Assets", "2", "3", "-5"),
    ] {
        let v = report(&book, &[&args[..], &["-i", account]].concat());
        exact(&v, "fees", fee);
        exact(&v, "taxes", tax);
        exact(&v, "profit", profit);
    }
    let single = book
        .replace("  Expenses:Fees 2 EUR\n", "")
        .replace("Expenses:Tax 3 EUR", "Expenses:Fees 5 EUR");
    for (account, fee, profit) in [
        ("Assets:B", "2", "-2"),
        ("Assets:Bank", "3", "-3"),
        ("Assets", "5", "-5"),
    ] {
        let v = report(&single, &[&args[..], &["-i", account]].concat());
        exact(&v, "fees", fee);
        exact(&v, "profit", profit);
        for row in v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["kind"] == "fee")
        {
            assert_eq!(row["posting_index"], 4);
            assert_eq!(row["payment_evidence"], "unique");
            assert_eq!(row["payments"].as_array().unwrap().len(), 1);
        }
    }
    let ambiguous = book.replace("3 EUR", "2 EUR");
    exact(
        &report(&ambiguous, &[&args[..], &["-i", "Assets"]].concat()),
        "profit",
        "-4",
    );
    assert!(
        run(
            &ambiguous,
            &[&args[..], &["-i", "Assets:B"]].concat(),
            "json",
            false
        )
        .contains("ambiguous transfer fee")
    );
}

#[test]
fn shared_converted_fee_inherits_the_only_investment_group() {
    let book = BOOK.replace("open Assets:B\n", "open Assets:B\n  returns-group: \"B\"\n")
        + r#"2024-01-02 * "Buy"
  Assets:B 1 XYZ {100 USD}
  Assets:Bank -81.6 EUR @@ 102 USD
  Expenses:Fees 2 USD
2024-01-02 price XYZ 100 USD
2024-01-02 price USD 0.9 EUR
"#;
    let rows = report(
        &book,
        &[PERIOD, &["--by-group", "--fee", "Expenses:Fees"]].concat(),
    );
    assert_eq!(rows.as_array().unwrap().len(), 2);
    for row in rows.as_array().unwrap() {
        let v = &row["report"];
        exact(v, "fees", "1.6");
        exact(v, "deposits", "81.6");
        exact(v, "profit", "8.4");
        let cost = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "fee")
            .unwrap();
        let payment = &cost["payments"][0];
        exact(payment, "rate", "1.25");
        exact(&payment["paid"], "number", "1.6");
        exact(&payment["received"], "number", "2");
        assert_eq!(payment["paid"]["currency"], "EUR");
        assert_eq!(payment["received"]["currency"], "USD");
    }
}

fn charged_accounts(postings: &str) -> String {
    BOOK.replace("open Assets:B\n", "open Assets:B\n  returns-group: \"B\"\n")
        .replace(
            "open Assets:Bank\n",
            "open Assets:Bank\n  returns-group: \"Bank\"\n",
        )
        + r#"2023-01-01 open Expenses:Tax
2023-01-01 open Equity:Seed
2023-12-01 * "Earlier deposits"
  Assets:B 20 EUR
  Assets:Bank 200 EUR
  Equity:Seed -220 EUR
2024-01-02 * "Payments"
"# + postings
}
const COST_ARGS: &[&str] = &[
    "--fee",
    "Expenses:Fees",
    "--tax",
    "Expenses:Tax",
    "--period",
    "ytd",
    "--end",
    "2024-01-02",
];
#[test]
fn transfer_principal_is_reserved_before_assigning_both_ends_costs() {
    for debit in [
        "  Assets:Bank -102 EUR\n",
        "  Assets:Bank -100 EUR\n  Assets:Bank -2 EUR\n",
    ] {
        let b = charged_accounts(&format!(
            "{debit}  Assets:B 100 EUR\n  Assets:B -3 EUR\n  Expenses:Fees 2 EUR\n  Expenses:Tax 3 EUR\n"
        ));
        for (account, deposit, withdrawal, fee, tax, profit) in [
            ("Assets:Bank", "0", "100", "2", "0", "-2"),
            ("Assets:B", "100", "0", "0", "3", "-3"),
            ("Assets", "0", "0", "2", "3", "-5"),
        ] {
            let v = report(&b, &[COST_ARGS, &["-i", account]].concat());
            for (key, n) in [
                ("deposits", deposit),
                ("withdrawals", withdrawal),
                ("fees", fee),
                ("taxes", tax),
                ("profit", profit),
            ] {
                exact(&v, key, n);
            }
        }
    }
}

#[test]
fn direct_charges_agree_between_groups_and_individual_accounts() {
    let b = charged_accounts(
        "  Assets:B -2 EUR\n  Assets:Bank -3 EUR\n  Expenses:Fees 2 EUR\n  Expenses:Tax 3 EUR\n",
    );
    let grouped = [COST_ARGS, &["-i", "Assets", "--by-group"]].concat();
    let groups = report(&b, &grouped);
    for (i, account, fee, tax, profit) in [
        (0, "Assets:B", "2", "0", "-2"),
        (1, "Assets:Bank", "0", "3", "-3"),
    ] {
        for v in [
            &report(&b, &[COST_ARGS, &["-i", account]].concat()),
            &groups[i + 1]["report"],
        ] {
            exact(v, "fees", fee);
            exact(v, "taxes", tax);
            exact(v, "profit", profit);
            exact(v, "deposits", "0");
            exact(v, "withdrawals", "0");
        }
    }
    let equal = b.replace("3 EUR", "2 EUR");
    for args in [grouped, [COST_ARGS, &["-i", "Assets:B"]].concat()] {
        assert!(run(&equal, &args, "json", false).contains("ambiguous fee or tax funding"));
    }
    let v = report(&equal, &[COST_ARGS, &["-i", "Assets"]].concat());
    exact(&v, "profit", "-4");
    assert_eq!(
        v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["payment_evidence"] == "unresolved")
            .count(),
        2
    );
}

#[test]
fn unrelated_transfer_never_claims_an_exchange_fee_twice() {
    let book = BOOK.to_owned()
        + r#"2023-01-01 open Assets:C
2023-01-01 open Expenses:Tax
2024-01-02 * "Trade and transfer"
  Assets:B 1 XYZ {100 USD}
  Assets:Bank -80 EUR @@ 100 USD
  Assets:Bank -2 USD
  Expenses:Fees 2 USD
  Assets:Bank -1 BTC
  Assets:C 1 BTC
2024-01-02 price XYZ 100 USD
2024-01-02 price USD 0.9 EUR
2024-01-02 price BTC 12 EUR
"#;
    for account in ["Assets:B", "Assets"] {
        let v = report(&book, &[COST_ARGS, &["-i", account]].concat());
        exact(&v, "profit", "8.2");
        exact(&v, "fees", "1.8");
        let p: Vec<_> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["payments"].as_array())
            .flatten()
            .filter(|p| p["purpose"] == "fee")
            .collect();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0]["source_posting"], 2);
        assert_eq!(p[0]["destination_posting"], 3);
    }
}

#[test]
fn direct_sale_commission_follows_the_payer_even_in_a_group() {
    for proceeds in [
        "  Assets:B 118 EUR\n",
        "  Assets:B 120 EUR\n  Assets:B -2 EUR\n",
    ] {
        let b = stock().replace("open Assets:B\n", "open Assets:B\n  returns-group: \"B\"\n")
            + &format!(
                "2024-01-02 * \"Sale\"\n  Assets:B -1 XYZ {{100 EUR}} @ 120 EUR\n{proceeds}  Expenses:Fees 2 EUR\n  Income:Gain -20 EUR\n"
            );
        let opts = [PERIOD, &["--gain", "Income:Gain", "--fee", "Expenses:Fees"]].concat();
        for v in [
            &report(&b, &opts),
            &report(&b, &[&opts[..], &["--by-group"]].concat())[0]["report"],
        ] {
            exact(v, "fees", "2");
            exact(v, "profit", "18");
            exact(v, "twr", "0.18");
            exact(v, "withdrawals", "0");
            let fee = v["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["kind"] == "fee")
                .unwrap();
            assert_eq!(
                fee["payments"][0]["source_posting"],
                if proceeds.contains("-2 EUR") { 2 } else { 1 }
            );
        }
    }
}

#[test]
fn replacement_lot_without_a_gain_row_starts_a_new_exposure() {
    for gain in ["", "  Income:Gain 0 USD\n"] {
        let b = stock()
            .replace("EUR", "USD")
            .replace("price XYZ 100 USD", "price XYZ 150 USD")
            + &format!(
                r#"2023-12-31 price USD 1 EUR
2024-01-02 price USD 0.8 EUR
2024-01-02 price XYZ 100 USD
2024-01-02 * "Rebuy"
  Assets:B -1 XYZ {{100 USD}}
  Assets:B 1 XYZ {{100 USD}}
{gain}2024-01-03 price USD 0.7 EUR
"#
            );
        let v = report(
            &b,
            &[
                "-i",
                "Assets:B",
                "--period",
                "ytd",
                "--end",
                "2024-01-03",
                "--gain",
                "Income:Gain",
            ],
        );
        exact(&v, "profit", "-80");
        exact(&v, "fx", "-40");
        exact(&v["local_gains"], "XYZ", "-50");
    }
}
#[test]
fn generic_income_is_not_proof_of_a_break_even_sale() {
    for (price, category, known) in [
        ("", "--income", false),
        (" @ 120 USD", "--income", true),
        ("", "--gain", true),
    ] {
        let b = stock().replace("EUR", "USD")
            + &format!(
                r#"2023-12-31 price USD 1 EUR
2024-01-02 price USD 0.9 EUR
2024-01-02 * "Sale"
  Assets:B -1 XYZ {{100 USD}}{price}
  Assets:Bank 118 USD
  Expenses:Fees 2 USD
  Income:Gain -20 USD
"#
            );
        let v = report(
            &b,
            &[PERIOD, &[category, "Income:Gain", "--fee", "Expenses:Fees"]].concat(),
        );
        exact(&v, "withdrawals", "106.2");
        if known {
            exact(&v["local_gains"], "XYZ", "20");
        } else {
            assert!(v["fx"].is_null());
            assert!(v["local_gains"].as_object().unwrap().is_empty());
            assert!(
                v["warnings"]
                    .to_string()
                    .contains("ambiguous sale proceeds")
            );
        }
    }
}
#[test]
fn exact_fx_counterparties_keep_individual_execution_rates() {
    for (debits, first) in [
        ("  Assets:Bank -100 USD\n  Assets:Other -200 USD", 2),
        (
            "  Assets:Bank -102 USD\n  Assets:Other -200 USD\n  Expenses:Fees 2 USD",
            2,
        ),
        (
            "  Assets:Bank -100 USD\n  Assets:Other -200 USD\n  Assets:Bank -2 USD\n  Expenses:Fees 2 USD",
            2,
        ),
        ("  Assets:Other -200 USD\n  Assets:Bank -100 USD", 3),
    ] {
        let b = BOOK.to_owned()
            + &format!(
                r#"2023-01-01 open Assets:C
2023-01-01 open Assets:Other
2024-01-02 * "FX"
  Assets:B 80 EUR @@ 100 USD
  Assets:C 190 EUR @@ 200 USD
{debits}
2024-01-02 price USD 0.9 EUR
"#
            );
        let opts = [PERIOD, &["--fee", "Expenses:Fees"]].concat();
        let v = report(&b, &[&opts[..], &["-i", "Assets:C"]].concat());
        let payments: Vec<_> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["payments"].as_array())
            .flatten()
            .filter(|p| p["purpose"] == "exchange")
            .collect();
        assert_eq!(payments.len(), 2);
        for (src, dest, rate) in [(first, 0, "0.8"), (5 - first, 1, "0.95")] {
            let item = payments
                .iter()
                .find(|p| p["destination_posting"] == dest)
                .unwrap();
            assert_eq!(item["source_posting"], src);
            assert_eq!(item["evidence"], "unique");
            exact(item, "rate", rate);
        }
        let v = report(&b, &[&opts[..], &["-i", "Assets:Bank"]].concat());
        exact(&v, "deposits", "0");
        exact(&v, "withdrawals", "0");
        exact(
            &v,
            "profit",
            if debits.contains("Expenses:Fees") {
                "-11.8"
            } else {
                "-10"
            },
        );
    }
}

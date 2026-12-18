//! Public CLI regressions for booking order and read-only report projections.
use std::process::Command;

fn run(src: &str, cmd: &str, args: &[&str], ok: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timeline.bean");
    std::fs::write(&path, src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_rledger"))
        .env("BEANCOUNT_DISABLE_LOAD_CACHE", "1")
        .arg(cmd)
        .arg(&path)
        .args(args)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.success(), ok, "{src}\n{text}\n{err}");
    if ok { text } else { format!("{text}{err}") }
}
fn print(src: &str) -> String {
    run(src, "query", &["PRINT"], true)
}
fn balances(src: &str, zone: &str) -> String {
    run(
        src,
        "report",
        &["balances", "--year", "2026", "--timezone", zone],
        true,
    )
}
const TRADES: &str = r#"2026-01-01 open Assets:Broker BTC "FIFO"
2026-01-01 open Assets:Cash EUR
2026-01-01 open Income:Gains EUR
2026-01-02T10:00:00.123456789Z * "Second"
  Assets:Broker 1 BTC {20 EUR}
  Assets:Cash
2026-01-02T09:00:00.123456789Z * "First"
  Assets:Broker 1 BTC {10 EUR}
  Assets:Cash
2026-01-02T11:00:00Z * "Sale"
  Assets:Broker -1 BTC {} @ 40 EUR
  Assets:Cash 40 EUR
  Income:Gains
2026-01-02T09:00:00Z price BTC 18 EUR
"#;
const MOVEMENT: &str = r#"option "display_precision" "BTC:0.0"
2026-01-01 open Assets:A BTC "FIFO"
2026-01-01 open Assets:B BTC "FIFO"
2026-01-01 open Assets:Cash EUR
2026-01-01 open Income:Gains EUR
2026-01-02T09:00:00Z * "First"
  Assets:A 1 BTC {10 EUR}
  Assets:Cash
2026-01-02T10:00:00Z * "Second"
  Assets:A 1 BTC {20 EUR}
  Assets:Cash
2026-12-31T21:30:00Z * "Move"
  transfer_id: "789"
  received: "2026-12-31T22:30:00Z"
  Assets:A -1.5 BTC
  Assets:B 1.5 BTC
2027-01-01T11:00:00Z * "Sale"
  Assets:B -1.5 BTC {} @ 40 EUR
  Assets:Cash 60 EUR
  Income:Gains
"#;

#[test]
fn timed_lots_use_execution_order_and_survive_print() {
    let journal = TRADES.replace("10:00:00.123456789Z", "11:00:00.123456790+02:00");
    let fifo = print(&journal);
    assert!(fifo.contains("-30 EUR") && fifo.contains("11:00:00.123456790+02:00"));
    assert_eq!(fifo, print(&fifo));
    let lifo = print(&journal.replace("FIFO", "LIFO"));
    let sale = lifo.split("\"Sale\"").nth(1).unwrap();
    assert!(
        sale.contains("{20 EUR") && sale.contains("-20 EUR"),
        "{lifo}"
    );
}

#[test]
fn sequence_then_execution_then_internal_id() {
    let head = "2026-01-01 open Assets:A\n2026-01-01 open Income:B\n";
    let mut entries = Vec::new();
    for (seq, execution, id) in [(10, 1, "last"), (2, 10, "third"), (2, 2, "b"), (2, 2, "a")] {
        entries.push(format!("2026-01-02T09:00:00Z * \"{id}\"\n  execution_sequence: {seq}\n  execution_id: \"{execution}\"\n  event_id: \"{id}\"\n  Assets:A 1 EUR\n  Income:B\n"));
    }
    let text = print(&format!("{head}{}", entries.concat()));
    let names: Vec<_> = text
        .lines()
        .filter_map(|line| line.split_once("* ").map(|(_, n)| n))
        .collect();
    assert_eq!(names, ["\"a\"", "\"b\"", "\"third\"", "\"last\""]);
    entries.reverse();
    assert_eq!(text, print(&format!("{head}{}", entries.concat())));
    assert!(
        run(
            &format!("{head}{}{}", entries[0], entries[0]),
            "query",
            &["PRINT"],
            false
        )
        .contains("duplicate event_id")
    );
}

#[test]
fn report_zone_only_moves_the_cutoff() {
    for zone in ["UTC", "America/New_York"] {
        let text = balances(MOVEMENT, zone);
        assert!(
            text.contains("Assets:B") && !text.contains("Assets:Transit"),
            "{text}"
        );
    }
    let cy = balances(MOVEMENT, "Asia/Nicosia");
    assert!(
        cy.contains("Assets:Transit") && !cy.contains("Assets:B") && cy.contains("0.5 BTC"),
        "{cy}"
    );
    let text = print(MOVEMENT);
    assert_eq!(text.matches("^xfer-789").count(), 2);
    assert!(text.contains("-40.0 EUR"), "{text}");
    assert_eq!(text, print(&text));
    assert_eq!(cy, balances(&text, "Asia/Nicosia"));
    run(
        MOVEMENT,
        "report",
        &["balances", "--timezone", "Bogus/Place"],
        false,
    );
}

#[test]
fn pending_return_and_single_receipt() {
    let movement = MOVEMENT.split("2027-01-01T").next().unwrap();
    let pending = movement.replace("2026-12-31T22:30:00Z", "pending");
    assert!(balances(&pending, "UTC").contains("Assets:Transit"));
    assert!(print(&pending).contains("event_id: \"xfer-789\""));
    let returned = movement.replace("received:", "returned_at:");
    let balances = balances(&returned, "UTC");
    assert!(
        !balances.contains("Assets:B") && !balances.contains("Assets:Transit"),
        "{balances}"
    );
    for bad in [
        movement.replace("22:30", "20:30"),
        movement.replace("Assets:B 1.5", "Assets:B 1"),
        movement.replace("received:", "received: \"pending\"\n  received:"),
        movement.replace(
            "received:",
            "returned_at: \"2027-01-01T00:00:00Z\"\n  received:",
        ),
        format!("{movement}  Assets:Cash -1 EUR\n  Assets:B 1 EUR\n"),
        movement.replace("1.5 BTC", "3 BTC"),
    ] {
        run(&bad, "query", &["PRINT"], false);
    }
}

#[test]
fn mixed_or_invalid_times_are_not_guessed() {
    for bad in [
        "",
        "T09:00:00",
        "T09:00:00.1234567891Z",
        "T35:00:00Z",
        "T23:59:60Z",
    ] {
        run(
            &TRADES.replace("T09:00:00.123456789Z", bad),
            "query",
            &["PRINT"],
            false,
        );
    }
    let src = "2026-01-02T00:30:00+02:00 price BTC 18 EUR\n";
    let text = print(src);
    assert!(
        text.contains("2026-01-01 price BTC") && text.contains("00:30:00+02:00"),
        "{text}"
    );
    assert_eq!(text, print(&text));
}

#[test]
fn an_older_lot_arriving_later_keeps_its_place() {
    let src = MOVEMENT
        .replace("Assets:A 1 BTC {20", "Assets:B 1 BTC {20")
        .replace("1.5 BTC", "1 BTC")
        .replace("60 EUR", "40 EUR");
    let journal = print(&src);
    let sale = journal.split("\"Sale\"").nth(1).unwrap();
    assert!(
        sale.contains("{10 EUR") && sale.contains("-30 EUR"),
        "{journal}"
    );
}

#[test]
fn acquisition_and_sale_use_the_same_calendar() {
    let src = MOVEMENT
        .replace("2026-01-02T09:00:00Z", "2026-01-01T22:30:00Z")
        .replace("2027-01-01T11:00:00Z", "2027-01-01T23:30:00Z");
    let gains = |zone: &str| run(&src, "report", &["capgains", "--timezone", zone], true);
    let utc = gains("UTC");
    let cy = gains("Asia/Nicosia");
    assert!(
        utc.contains("2026-01-01") && utc.contains("2027-01-01"),
        "{utc}"
    );
    assert_eq!(cy.matches("2026-01-02").count(), 2, "{cy}");
    assert_eq!(cy.matches("2027-01-02").count(), 2, "{cy}");
    for report in [utc, cy] {
        assert!(report.contains("40 EUR"));
    }
}

#[test]
fn duplicate_receipt_diagnostic_identifies_the_actual_problem() {
    let src = MOVEMENT.replace("received:", "received: \"pending\"\n  received:");
    let err = run(&src, "check", &[], false);
    assert!(
        err.contains("duplicate metadata") && err.contains("received"),
        "{err}"
    );
}

#[test]
fn labels_and_explicit_dates_do_not_overrule_fill_order() {
    for source in [
        TRADES.replace("20 EUR}", r#"20 EUR, "new"}"#),
        TRADES
            .replace("20 EUR}", r#"20 EUR, "b"}"#)
            .replace("10 EUR}", r#"10 EUR, "a"}"#),
        TRADES.replace(" EUR}", " EUR, 2026-01-02}"),
    ] {
        for (method, gain) in [("FIFO", "-30 EUR"), ("LIFO", "-20 EUR")] {
            let text = print(&source.replace("FIFO", method));
            assert!(
                text.split("\"Sale\"").last().unwrap().contains(gain),
                "{text}"
            );
            assert_eq!(text, print(&text));
        }
    }
}

#[test]
fn permanent_id_copy_is_idempotent_and_preserves_input() {
    let src = TRADES.replace("10:00:00.123456789Z", "09:00:00.123456789Z");
    let err = run(&src, "check", &[], false);
    assert!(err.contains("assign-ids"), "{err}");
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.bean");
    let out = dir.path().join("out.bean");
    std::fs::write(&input, &src).unwrap();
    let save = || {
        Command::new(env!("CARGO_BIN_EXE_rledger"))
            .arg("assign-ids")
            .arg(&input)
            .arg("--output")
            .arg(&out)
            .output()
            .unwrap()
    };
    let p = save();
    assert!(p.status.success(), "{:?}", p.stderr);
    assert_eq!(std::fs::read_to_string(input.clone()).unwrap(), src);
    let saved = std::fs::read_to_string(&out).unwrap();
    assert_eq!(saved.matches("event_id:").count(), 4);
    assert_eq!(saved, rustledger_loader::assign_event_ids(&saved).unwrap());
    assert!(!save().status.success());
    assert_eq!(saved, std::fs::read_to_string(out).unwrap());
    let edited = saved.replace("Second", "Second?");
    assert_eq!(print(&saved).replace("Second", "Second?"), print(&edited));
}

#[test]
fn timed_csv_fills_have_distinct_saved_ids() {
    let data =
        "Date,Description,Amount\n2026-01-02 12:00:00,Credit,10\n2026-01-02 12:00:00,Credit,10\n";
    let out = run(
        data,
        "extract",
        &[
            "--date-format",
            "%Y-%m-%d %H:%M:%S",
            "--timezone",
            "UTC",
            "--narration-column",
            "Description",
        ],
        true,
    );
    let ids: Vec<_> = out.lines().filter(|l| l.contains("event_id:")).collect();
    assert_eq!(ids.len(), 2, "{out}");
    assert_ne!(ids[0], ids[1]);
    let journal =
        format!("2026-01-01 open Assets:Bank:Checking\n2026-01-01 open Income:Unknown\n{out}");
    run(&journal, "check", &[], true);
}

#[test]
fn receipts_precede_disposals_at_the_same_instant() {
    let src = MOVEMENT
        .replace("2027-01-01T11:00:00Z", "2026-12-31T22:30:00Z")
        .replace(
            "\"Sale\"",
            "\"Sale\"\n  execution_sequence: 2\n  event_id: \"a\"",
        );
    let text = print(&src);
    assert!(text.contains("-40.0 EUR"), "{text}");
    assert_eq!(text, print(&text));
}

#[test]
fn fees_reduce_the_remaining_basis_and_cannot_overdraw() {
    let base = MOVEMENT.split("2027-01-01T").next().unwrap();
    let fee = format!(
        "{base}  Assets:A -0.1 BTC\n  Expenses:Fee 0.1 BTC\n2026-01-01 open Expenses:Fee\n"
    );
    let held = balances(&fee, "UTC");
    assert!(held.contains("0.4 BTC { 20 EUR"), "{held}");
    let exported = print(&fee);
    assert_eq!(held, balances(&exported, "UTC"));
    run(&fee.replace("0.1 BTC", "0.6 BTC"), "check", &[], false);
    let empty = base.replace("1.5 BTC", "2 BTC");
    let second = format!(
        "{empty}2026-12-31T23:00:00Z * \"Again\"\n  transfer_id: \"second\"\n  Assets:A -1 BTC\n  Assets:B 1 BTC\n"
    );
    assert!(run(&second, "check", &[], false).contains("insufficient"));
}

#[test]
fn pending_lots_are_protected_and_independent() {
    let base = MOVEMENT
        .split("2027-01-01T")
        .next()
        .unwrap()
        .replace("2026-12-31T22:30:00Z", "pending")
        .replace("1.5 BTC", "1 BTC");
    let independent = format!(
        "{base}2026-01-01 open Assets:C\n2026-01-01 open Assets:D\n2026-01-01 open Equity:Start\n2026-02-01 * \"Fund\"\n  Assets:C 1 BTC\n  Equity:Start -1 BTC\n2026-12-31 * \"Independent\"\n  transfer_id: \"other\"\n  received: \"pending\"\n  Assets:C -1 BTC\n  Assets:D 1 BTC\n"
    );
    run(&independent, "check", &[], true);
    for source in [base.clone(), print(&base)] {
        let stray = format!(
            "{source}\n2026-12-31T23:00:00Z * \"Stray\"\n  Assets:Transit -1 BTC {{}}\n  Assets:B 1 BTC {{10 EUR}}\n"
        );
        assert!(run(&stray, "check", &[], false).contains("reserved for linked transfers"));
    }
    let pending = print(&base);
    assert!(pending.contains("transfer_pending: TRUE"), "{pending}");
    run(
        &pending.replace("transfer_pending: TRUE", "transfer_pending: FALSE"),
        "check",
        &[],
        false,
    );
    let full = print(MOVEMENT);
    run(
        &full.replace(
            "transfer_receipt: \"xfer-789\"",
            "transfer_receipt: \"other\"",
        ),
        "check",
        &[],
        false,
    );
}

#[test]
fn average_to_fifo_carries_an_undated_pool() {
    let src = MOVEMENT.replacen("FIFO", "AVERAGE", 1);
    let text = print(&src);
    assert_eq!(text, print(&text));
    let sale = text.split("\"Sale\"").nth(1).unwrap();
    assert!(
        sale.contains("{15 EUR}") && sale.contains("-37.5 EUR"),
        "{sale}"
    );
    let gains = run(&text, "report", &["capgains"], true);
    assert!(
        !gains.contains("2026-12-31") && gains.contains("??"),
        "{gains}"
    );
}

const PORTFOLIO: &str = r#"2026-01-01 open Assets:A BTC "FIFO"
2026-01-01 open Assets:B BTC "FIFO"
2026-01-01 open Assets:Cash EUR
2026-01-02T09:00:00Z * "a"
  Assets:A 1 BTC {100 EUR}
  Assets:Cash
2026-01-02 price BTC 100 EUR
2026-06-10 price BTC 110 EUR
2026-08-20 price BTC 160 EUR
2026-12-30 price BTC 180 EUR
"#;

#[test]
fn internal_transfers_preserve_both_returns_at_every_cutoff() {
    let src = format!(
        "{PORTFOLIO}2026-06-10T10:00:00Z * \"Move\"\n  transfer_id: \"t\"\n  received: \"2026-08-20T13:00:00Z\"\n  Assets:A -1 BTC\n  Assets:B 1 BTC\n"
    );
    for end in ["2026-06-11", "2026-12-31"] {
        let returns = |s: &str| {
            run(
                s,
                "report",
                &[
                    "returns",
                    "--investments",
                    "Assets:A",
                    "--investments",
                    "Assets:B",
                    "--currency",
                    "EUR",
                    "--end",
                    end,
                ],
                true,
            )
        };
        let control = returns(PORTFOLIO);
        assert_eq!(returns(&src), control);
        assert_eq!(returns(&print(&src)), control);
        if end == "2026-12-31" {
            assert_eq!(control.matches("80.58%").count(), 2);
        }
    }
}

#[test]
fn host_timezone_does_not_change_returns_or_simplefin() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("statement.bean");
    let in_zone = |tz: &str, args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_rledger"))
            .env("TZ", tz)
            .env("BEANCOUNT_DISABLE_LOAD_CACHE", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let path = path.to_str().unwrap();
    std::fs::write(path, PORTFOLIO.replace("2026-", "2020-")).unwrap();
    let args = [
        "report",
        path,
        "returns",
        "--investments",
        "Assets:A",
        "--currency",
        "EUR",
        "--timezone",
        "UTC",
    ];
    assert_eq!(
        in_zone("Pacific/Kiritimati", &args),
        in_zone("Pacific/Pago_Pago", &args)
    );
    std::fs::write(path,"2020-01-01 open Assets:Account USD\n  simplefin-id: \"ACT-0001\"\n  simplefin-key: \"acct\"\n2020-01-01 open Expenses:Unknown\n2020-01-01 open Income:Unknown\n").unwrap();
    let args = [
        "extract",
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/simplefin/scenarios/10-timestamps/response.json"
        ),
        "--existing",
        path,
        "--today",
        "2026-12-10",
    ];
    let result = in_zone("America/New_York", &args);
    assert_eq!(result, in_zone("Europe/Vienna", &args));
    assert!(
        result
            .lines()
            .any(|l| l.starts_with("2026-12-01") && l.contains("TRN-ts2"))
    );
}

#[test]
fn balances_and_gains_agree_on_local_acquisition_day() {
    let src = MOVEMENT
        .replace("2026-01-02T09:00:00Z", "2026-01-01T22:30:00Z")
        .replace("10 EUR}", "10 EUR, \"first\"}");
    let cy = balances(&src, "Asia/Nicosia");
    assert!(
        cy.contains("10 EUR, 2026-01-02") && !cy.contains("2026-01-01"),
        "{cy}"
    );
    let gains = run(
        &src,
        "report",
        &["capgains", "--timezone", "Asia/Nicosia"],
        true,
    );
    assert_eq!(gains.matches("2026-01-02").count(), 2);
}

const CASH: &str = r#"2026-01-01 open Assets:A
2026-01-01 open Assets:B
2026-01-01 open Equity:Start
2026-01-02 * "Fund"
  Assets:A 100 EUR
  Equity:Start -100 EUR
"#;
const SEND: &str = r#"2026-12-31T10:00:00Z * "Send"
  transfer_id: "one"
  received: "2027-01-02T12:00:00Z"
  Assets:A -80 EUR
  Assets:B 80 EUR
"#;

#[test]
fn transfer_funding_survives_print_and_historical_edits() {
    for instruction in [
        SEND.to_owned(),
        SEND.replace("2027-01-02T12:00:00Z", "pending"),
        SEND.replace("received:", "returned_at:"),
        SEND.replace("  received: \"2027-01-02T12:00:00Z\"\n", ""),
    ] {
        let source = format!("{CASH}{instruction}");
        let snapshot = print(&source);
        assert_eq!(print(&snapshot), snapshot);
        for s in [source, snapshot] {
            let edited = s.replace("100 EUR", "20 EUR");
            assert!(run(&edited, "check", &[], false).contains("insufficient"));
            run(&edited, "report", &["balances"], false);
        }
    }
}

#[test]
fn transfers_use_report_padding_and_protect_transit() {
    let opening = CASH.split("2026-01-02").next().unwrap();
    let funded = format!(
        "{opening}2026-01-02 pad Assets:A Equity:Start\n2026-01-03 balance Assets:A 100 EUR\n{SEND}"
    );
    assert!(balances(&funded, "UTC").contains("20 EUR"));
    run(&print(&funded), "check", &[], true);
    let corrected = format!(
        "{CASH}2026-02-01 pad Assets:A Equity:Start\n2026-02-02 balance Assets:A 20 EUR\n{SEND}"
    );
    assert!(run(&corrected, "check", &[], false).contains("insufficient"));
    let pending = SEND.replace("2027-01-02T12:00:00Z", "pending");
    for pair in ["Assets:Transit Equity:Start", "Equity:Start Assets:Transit"] {
        let bad = format!(
            "{CASH}{pending}2027-01-02 pad {pair}\n2027-01-03 balance Assets:Transit 0 EUR\n"
        );
        assert!(run(&bad, "check", &[], false).contains("transit"));
    }
}

#[test]
fn transfer_ids_and_links_are_checked_across_imports() {
    let saved = print(&format!("{CASH}{SEND}"));
    let other = SEND.replace("80 EUR", "10 EUR").replace(
        "  transfer_id:",
        "  event_id: \"different\"\n  transfer_id:",
    );
    assert!(
        run(&format!("{saved}\n{other}"), "check", &[], false).contains("duplicate transfer_id")
    );
    run(
        &saved.replacen("^xfer-one", "^xfer-wrong", 1),
        "check",
        &[],
        false,
    );
}

#[test]
fn pending_and_returned_destinations_are_real_and_preserve_evidence() {
    for instruction in [
        SEND.replace("2027-01-02T12:00:00Z", "pending"),
        SEND.replace("received:", "returned_at:"),
    ] {
        let src = format!("{CASH}{instruction}    external_ref: \"destination-proof\"\n");
        let text = print(&src);
        assert_eq!(text, print(&text));
        assert_eq!(text.matches("destination-proof").count(), 1);
        assert!(
            text.split("transfer_receipt:")
                .next()
                .unwrap()
                .contains("destination-proof")
        );
        for journal in [src, text] {
            let typo = journal.replacen(
                "2026-01-01 open Assets:B",
                "2026-01-01 open Assets:Elsewhere",
                1,
            );
            assert!(run(&typo, "check", &[], false).contains("never opened"));
        }
    }
}

#[test]
fn unrelated_transfers_may_share_the_fee_account() {
    let src = format!(
        r#"{CASH}2026-01-01 open Expenses:Fees
2026-01-01 open Assets:C
2026-01-01 open Assets:D
2026-01-03 * "Fund C"
  Assets:C 120 EUR
  Equity:Start -120 EUR
{SEND}  Assets:A -1 EUR
  Expenses:Fees 1 EUR
2026-12-31 * "Other"
  transfer_id: "two"
  received: "pending"
  Assets:C -50 EUR
  Assets:D 50 EUR
  Assets:C -1 EUR
  Expenses:Fees 1 EUR
"#
    );
    let text = print(&src);
    assert_eq!(text, print(&text));
    assert!(balances(&src, "UTC").contains("130 EUR"));
}

#[test]
fn csv_uses_row_zone_and_checks_offsets() {
    let extract = |t: &str, fmt: &str, ok| {
        run(
            &format!("Date,Description,Amount\n{t},Buy,1\n"),
            "extract",
            &[
                "--date-format",
                fmt,
                "--timezone",
                "Asia/Nicosia",
                "--narration-column",
                "Description",
            ],
            ok,
        )
    };
    let fmt = "%Y-%m-%d %H:%M:%S %Q";
    let out = extract("2026-01-01 01:30:00 Europe/Vienna", fmt, true);
    assert!(
        out.contains("2026-01-01T00:30:00Z") && out.contains("source_zone: \"Europe/Vienna\""),
        "{out}"
    );
    for date in ["2026-10-25", "2026-03-29"] {
        extract(&format!("{date} 02:30:00 Europe/Vienna"), fmt, false);
    }
    let fmt = "%Y-%m-%d %H:%M:%S%z %Q";
    assert!(extract("2026-10-25 02:30:00+0100 Europe/Vienna", fmt, true).contains("01:30:00Z"));
    extract("2026-10-25 02:30:00+0300 Europe/Vienna", fmt, false);
}

#[test]
fn local_acquisition_day_keeps_intraday_fill_order() {
    let local = TRADES
        .replace("10:00:00.123456789Z", "01:10:00+02:00")
        .replace("09:00:00.123456789Z", "00:10:00+02:00");
    for src in [
        local.replace("10 EUR}", "10 EUR, 2026-01-02}"),
        local.replace(" EUR}", " EUR, 2026-01-02}"),
    ] {
        for (method, gain) in [("FIFO", "-30 EUR"), ("LIFO", "-20 EUR")] {
            let text = print(&src.replace("FIFO", method));
            assert!(
                text.split("\"Sale\"").last().unwrap().contains(gain),
                "{text}"
            );
            assert_eq!(text, print(&text));
        }
    }
}

#[test]
fn historical_fill_correction_refreshes_its_exported_lot() {
    let (buys, sale) = TRADES.split_once("2026-01-02T11:00:00Z").unwrap();
    let sale = format!("2026-01-02T12:00:00Z{sale}");
    let edited = print(buys).replace("09:00:00.123456789Z", "11:00:00.123456789Z");
    let corrected = print(&format!("{edited}\n{sale}"));
    assert!(
        corrected
            .split("\"Sale\"")
            .last()
            .unwrap()
            .contains("-20 EUR"),
        "{corrected}"
    );
    assert_eq!(corrected, print(&corrected));
}

#[test]
fn historical_edits_rebook_a_previously_inferred_sale() {
    let old = print(TRADES);
    let revised = old.replace("09:00:00.123456789Z", "10:59:59.999999999Z");
    let corrected = print(&revised);
    assert!(
        corrected
            .split("\"Sale\"")
            .last()
            .unwrap()
            .contains("-20 EUR"),
        "{corrected}"
    );
    assert_eq!(corrected, print(&corrected));
    let manual = TRADES.replace("-1 BTC {}", "-1 BTC {10 EUR}");
    let revised = print(&manual).replace("09:00:00.123456789Z", "10:59:59.999999999Z");
    assert!(
        print(&revised)
            .split("\"Sale\"")
            .last()
            .unwrap()
            .contains("-30 EUR")
    );
}

#[test]
fn historical_edits_reselect_transferred_lots_before_sale() {
    for method in ["FIFO", "LIFO", "AVERAGE"] {
        let source =
            rustledger_loader::assign_event_ids(&MOVEMENT.replacen("FIFO", method, 1)).unwrap();
        let revise = |s: &str| s.replace("09:00:00Z", "10:15:00Z");
        let recalculated = print(&revise(&source));
        let replay = print(&revise(&print(&source)));
        assert_eq!(recalculated, replay);
        assert_eq!(replay, print(&replay));
    }
}

#[test]
fn adjustments_precede_calendar_projection() {
    let opening = CASH.split("2026-01-02").next().unwrap();
    let src = format!(
        r#"{opening}2026-01-01 pad Assets:A Equity:Start
2026-01-02T23:30:00Z * "Add"
  Assets:A 10 EUR
  Equity:Start -10 EUR
2026-01-03 balance Assets:A 100 EUR
"#
    );
    for ledger in [src.clone(), format!("{src}{SEND}")] {
        let control = balances(&ledger, "UTC");
        assert!(control.contains("-100 EUR"));
        for zone in ["America/New_York", "Asia/Nicosia"] {
            assert_eq!(balances(&ledger, zone), control);
            assert_eq!(balances(&print(&ledger), zone), control);
        }
    }
}

#[test]
fn replay_refreshes_sales_after_insertions_and_sale_time_changes() {
    let source = rustledger_loader::assign_event_ids(&TRADES.replace("FIFO", "LIFO")).unwrap();
    let export = print(&source);
    let insert = r#"2026-01-02T10:30:00Z * "Inserted"
  event_id: "new"
  Assets:Broker 1 BTC {18 EUR}
  Assets:Cash
"#;
    let revised = print(&format!("{export}\n{insert}"));
    assert_eq!(revised, print(&format!("{source}{insert}")));
    assert!(revised.contains("-22 EUR"));
    let earlier = |s: &str| s.replace("11:00:00Z", "09:30:00Z");
    let corrected = print(&earlier(&export));
    assert_eq!(corrected, print(&earlier(&source)));
    assert!(corrected.contains("-30 EUR"));
}

#[test]
fn basis_added_after_a_transfer_reaches_the_sale() {
    let src = MOVEMENT
        .replace("1.5 BTC", "1 BTC")
        .replace("60 EUR", "40 EUR");
    let (book, sale) = src.split_once("2027-01-01T").unwrap();
    let uncosted = book
        .replace("{10 EUR}", "@ 10 EUR")
        .replace("{20 EUR}", "@ 20 EUR");
    let corrected = print(&uncosted)
        .replace("@ 10 EUR", "{10 EUR}")
        .replace("@ 20 EUR", "{20 EUR}");
    let result = print(&format!("{corrected}\n2027-01-01T{sale}"));
    assert!(result.contains("-30 EUR"), "{result}");
    assert_eq!(result, print(&result));
}

#[test]
fn transfer_replay_rejects_diverted_fees_and_unrelated_receipt_postings() {
    let src = format!(
        "{CASH}2026-01-01 open Assets:C\n2026-01-01 open Expenses:Fees\n{SEND}  Assets:A -5 EUR\n  Expenses:Fees 5 EUR\n"
    );
    for s in [src.clone(), print(&src)] {
        let bad = s.replace("  Expenses:Fees", "  Assets:C");
        assert!(run(&bad, "check", &[], false).contains("expense"));
    }
    let bad = format!("{}\n  Assets:A -10 EUR\n  Assets:C 10 EUR\n", print(&src));
    run(&bad, "check", &[], false);
}

#[test]
fn check_destination_dates_and_currencies_before_booking() {
    for instruction in [
        SEND.to_owned(),
        SEND.replace("2027-01-02T12:00:00Z", "pending"),
        SEND.replace("received:", "returned_at:"),
        SEND.replace("  received: \"2027-01-02T12:00:00Z\"\n", ""),
    ] {
        let src = format!("{CASH}{instruction}");
        for s in [src.clone(), print(&src)] {
            for bad in [
                s.replace("open Assets:B", "open Assets:B USD"),
                s.replace("open Assets:B", "open Assets:B\n2026-05-01 close Assets:B"),
                s.replace("2026-01-01 open Assets:B", "2027-01-01 open Assets:B"),
            ] {
                assert!(run(&bad, "check", &[], false).contains("destination"));
                run(&bad, "report", &["balances"], false);
            }
        }
    }
}

#[test]
fn journal_requires_consistent_zone_annotations() {
    let journal = |when: &str| {
        CASH.replace(
            "2026-01-02 * \"Fund\"",
            &format!("{} * \"Fund\"\n  executed_at: \"{when}\"", &when[..10]),
        )
    };
    for bad in [
        "2026-03-29T02:30:00+01:00[Europe/Vienna]",
        "2026-10-25T02:30:00+03:00[Europe/Vienna]",
        "2026-01-02T09:00:00+02:00[America/New_York]",
    ] {
        run(&journal(bad), "check", &[], false);
    }
    for offset in ["+01:00", "+02:00"] {
        let s = journal(&format!("2026-10-25T02:30:00{offset}[Europe/Vienna]"));
        assert_eq!(print(&s), print(&print(&s)));
    }
}

#[test]
fn within_day_order_is_independent_of_line_order_without_inventing_a_clock() {
    for field in ["execution_sequence", "execution_id"] {
        let s = TRADES
            .replace(
                "T10:00:00.123456789Z * \"Second\"",
                &format!(" * \"Second\"\n  {field}: 10"),
            )
            .replace(
                "T09:00:00.123456789Z * \"First\"",
                &format!(" * \"First\"\n  {field}: 2"),
            )
            .replace("2026-01-02T11:00:00Z", "2026-01-03");
        let s = rustledger_loader::assign_event_ids(&s).unwrap();
        let exported = print(&s);
        assert!(exported.contains("-30 EUR"), "{exported}");
        assert_eq!(exported, print(&exported));
        assert_eq!(balances(&s, "Pacific/Kiritimati"), balances(&s, "UTC"));
        run(
            &s.replace(&format!("{field}: 2"), &format!("{field}: -1")),
            "check",
            &[],
            false,
        );
    }
}

#[test]
fn unix_csv_units_use_utc_and_preserve_nanoseconds() {
    for (fmt, value, instant) in [
        ("%s", "1767344400", "2026-01-02T09:00:00Z"),
        ("unix-ms", "1767344400123", "2026-01-02T09:00:00.123Z"),
        ("unix-us", "1767344400123456", "2026-01-02T09:00:00.123456Z"),
        (
            "unix-ns",
            "1767344400123456789",
            "2026-01-02T09:00:00.123456789Z",
        ),
        ("unix-ns", "-1", "1969-12-31T23:59:59.999999999Z"),
    ] {
        let out = run(
            &format!("Date,Description,Amount\n{value},Trade,1\n"),
            "extract",
            &[
                "--date-format",
                fmt,
                "--timezone",
                "Asia/Nicosia",
                "--narration-column",
                "Description",
            ],
            true,
        );
        assert!(
            out.contains(instant)
                && out.contains(&format!("source_time: \"{value}\""))
                && out.contains("event_id:"),
            "{out}"
        );
    }
}

#[test]
fn simultaneous_receipt_keeps_original_offset() {
    let src = format!("{CASH}{SEND}").replace("2027-01-02T12:00:00Z", "2026-12-31T11:00:00+01:00");
    let export = print(&src);
    assert!(!export.contains("Assets:Transit"));
    assert!(export.contains("2026-12-31T11:00:00+01:00"));
    assert_eq!(print(&export), export);
    run(
        &export.replace("11:00:00+01:00", "12:00:00+01:00"),
        "check",
        &[],
        false,
    );
}

#[test]
fn strict_whole_inventory_sale_survives_reload() {
    let source = TRADES
        .replace("FIFO", "STRICT")
        .replace("-1 BTC", "-2 BTC")
        .replace("40 EUR\n  Income", "80 EUR\n  Income");
    let export = print(&source);
    assert!(export.contains("-50 EUR"));
    assert_eq!(print(&export), export);
}

#[test]
fn unspecified_order_follows_sequenced_purchases_on_that_day() {
    let s = TRADES
        .replace(
            "T10:00:00.123456789Z * \"Second\"",
            " * \"Second\"\n  execution_sequence: 2",
        )
        .replace(
            "T09:00:00.123456789Z * \"First\"",
            " * \"First\"\n  execution_sequence: 1",
        )
        .replace("T11:00:00Z", "");
    let export = print(&s);
    assert!(export.contains("-30 EUR"), "{export}");
    assert_eq!(print(&export), export);
    let s = s.replace("  execution_sequence: 2\n", "");
    assert!(print(&s).contains("-30 EUR"));
}

#[test]
fn return_checks_the_actual_receiving_account() {
    let source = format!("{CASH}2027-01-01 close Assets:B\n{SEND}");
    run(&source, "check", &[], false);
    let returned = source.replace("received:", "returned_at:");
    run(&returned, "check", &[], true);
    assert_eq!(print(&returned), print(&print(&returned)));
}

#[test]
fn date_only_insertions_rebook_inferred_sales() {
    let source = TRADES
        .replace("T10:00:00.123456789Z", "")
        .replace("T09:00:00.123456789Z", "")
        .replace("T11:00:00Z", "")
        .replace("T09:00:00Z", "");
    let inserted = "2026-01-01 * \"Previous\"\n  Assets:Broker 1 BTC {12 EUR}\n  Assets:Cash\n";
    let revised = print(&format!("{}\n{inserted}", print(&source)));
    assert!(revised.contains("-28 EUR"), "{revised}");
    assert_eq!(revised, print(&format!("{source}{inserted}")));
}

#[test]
fn timed_headers_cannot_hide_a_residual() {
    for time in [
        "T12:00:00Z",
        "T12:00:00.000000001+02:00",
        "T12:00:00+01:00[Europe/Vienna]",
    ] {
        let s = CASH
            .replace("2026-01-02", &format!("2026-01-02{time}"))
            .replace("-100 EUR", "-103 EUR");
        assert!(run(&s, "check", &[], false).contains("E3001"));
        run(&s, "report", &["balances"], false);
    }
    let trade = TRADES.replace("  Income:Gains\n", "  Income:Gains -27 EUR\n");
    assert!(run(&trade, "check", &[], false).contains("E3001"));
}

#[test]
fn direct_headers_accept_both_sides_of_the_autumn_overlap() {
    for offset in ["+01:00", "+02:00", "+03:00"] {
        let time = format!("2026-10-25T02:15:00{offset}[Europe/Vienna]");
        let journal = CASH.replace("2026-01-02", &time);
        if offset == "+03:00" {
            run(&journal, "check", &[], false);
        } else {
            let exported = print(&journal);
            assert!(exported.contains(&time));
            assert_eq!(exported, print(&exported));
        }
    }
}

#[test]
fn duplicate_filter_preserves_different_fills_in_either_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.bean");
    let header = "Date,Description,Amount\n";
    let first = "2026-01-02 12:00:00.000000001,Fill,10\n";
    let second = "2026-01-02 12:00:00.000000002,Fill,10\n";
    let mut args = vec![
        "--date-format",
        "%Y-%m-%d %H:%M:%S%.f",
        "--timezone",
        "UTC",
        "--narration-column",
        "Description",
    ];
    let old = run(&format!("{header}{first}"), "extract", &args, true);
    let book =
        format!("2026-01-01 open Assets:Bank:Checking\n2026-01-01 open Income:Unknown\n{old}");
    std::fs::write(&path, &book).unwrap();
    args.extend(["--existing", path.to_str().unwrap()]);
    for rows in [
        format!("{second}{first}"),
        format!("{first}{second}"),
        second.to_owned(),
    ] {
        let fresh = run(&format!("{header}{rows}"), "extract", &args, true);
        assert!(fresh.contains("000000002Z"), "{fresh}");
        assert_eq!(fresh.matches("event_id:").count(), 1);
        run(&format!("{book}\n{fresh}"), "check", &[], true);
    }
    let repeat = run(&format!("{header}{first}{first}"), "extract", &args, true);
    assert_eq!(repeat.matches("event_id:").count(), 1);
}

#[test]
fn currency_constraints_survive_a_corrected_sale_and_transfer() {
    let trade = TRADES
        .replace("FIFO", "LIFO")
        .replace("BTC {}", "BTC {EUR}")
        .replace("  Income:Gains\n", "  Income:Gains EUR\n");
    let transfer = MOVEMENT
        .replace("FIFO", "LIFO")
        .replace("1.5 BTC", "1 BTC")
        .replace("60 EUR", "40 EUR")
        .replace("Assets:A -1 BTC\n", "Assets:A -1 BTC {EUR}\n");
    for (book, account) in [(trade, "Assets:Broker"), (transfer, "Assets:A")] {
        let journal = rustledger_loader::assign_event_ids(&book).unwrap();
        let insert = format!(
            "\n2026-01-02T10:30:00Z * \"New\"\n  {account} 1 BTC {{18 EUR}}\n  Assets:Cash\n"
        );
        let s = print(&format!("{journal}{insert}"));
        assert!(s.contains("-22 EUR"), "{s}");
        assert_eq!(s, print(&format!("{}{insert}", print(&journal))));
        assert_eq!(s, print(&s));
    }
}

#[test]
fn removing_the_clock_releases_the_old_lot_origin() {
    let src =
        rustledger_loader::assign_event_ids(&TRADES.replace("2026-01-02T11", "2026-01-04T11"))
            .unwrap();
    let corrected = src.replace("2026-01-02T09:00:00.123456789Z", "2026-01-03");
    let exported = print(&src)
        .replace("2026-01-02 * \"First\"", "2026-01-03 * \"First\"")
        .replace("  executed_at: \"2026-01-02T09:00:00.123456789Z\"\n", "");
    let after = print(&exported);
    assert!(after.contains("-20 EUR"), "{after}");
    assert_eq!(after, print(&corrected));
}

#[test]
fn inferred_cash_rebooks_after_purchase_cost_change() {
    let src = rustledger_loader::assign_event_ids(TRADES).unwrap();
    let corrected = print(&print(&src).replace("{20 EUR,", "{25 EUR,"));
    assert_eq!(corrected, print(&src.replace("{20 EUR}", "{25 EUR}")));
    assert!(corrected.contains("-25 EUR"));
}

#[test]
fn strict_multi_lot_fee_rebooks_as_a_single_fee() {
    let purchases = MOVEMENT
        .split("2026-12-31T")
        .next()
        .unwrap()
        .replace("FIFO", "STRICT");
    let book = format!(
        r#"{purchases}2026-01-01 open Expenses:Fees
2026-01-02T11:00:00Z * "Third"
  Assets:A 1 BTC {{30 EUR}}
  Assets:Cash
2026-01-03T11:00:00Z * "Move"
  transfer_id: "all"
  Assets:A -1 BTC {{30 EUR}}
  Assets:B 1 BTC
  Assets:A -2 BTC
  Expenses:Fees 2 BTC
"#
    );
    let export = print(&book);
    assert_eq!(export, print(&export));
    assert_eq!(export.matches("  Expenses:Fees").count(), 2);
}

#[test]
fn transfers_check_endpoint_and_fee_accounts_on_both_paths() {
    let src = format!("{CASH}{SEND}");
    for s in [&src, &print(&src)] {
        for other in ["Income:Pay", "Expenses:Food", "Equity:Other"] {
            for endpoint in ["Assets:A", "Assets:B"] {
                assert!(run(&s.replace(endpoint, other), "check", &[], false).contains("endpoint"));
            }
        }
        run(
            &s.replace("Assets:B", "Liabilities:Card"),
            "check",
            &[],
            true,
        );
    }
    let invalid = format!(
        "{src}  Expenses:Fees -1 EUR\n  Expenses:Fees 1 EUR\n2026-01-01 open Expenses:Fees\n"
    );
    assert!(run(&invalid, "check", &[], false).contains("different accounts"));
}

#[test]
fn uncosted_withdrawal_beside_costed_lots_requires_explicit_intent() {
    let book = TRADES
        .replace("BTC {}", "BTC")
        .replace("  Income:Gains\n", "");
    for s in [
        book.clone(),
        book.replace(" @ 40 EUR", "")
            .replace("40 EUR", "1 BTC")
            .replace("Assets:Cash EUR", "Assets:Cash"),
    ] {
        assert!(run(&s, "check", &[], false).contains("uncosted withdrawal"));
        run(&s, "report", &["capgains"], false);
        let explicit = s
            .replace(
                "\n  Assets:Cash 4",
                "\n    allow_uncosted: TRUE\n  Assets:Cash 4",
            )
            .replace(
                "\n  Assets:Cash 1",
                "\n    allow_uncosted: TRUE\n  Assets:Cash 1",
            );
        run(&explicit, "check", &[], true);
        assert_eq!(print(&explicit), print(&print(&explicit)));
    }
}

#[test]
fn one_blank_settlement_rebooks_multiple_currencies() {
    let source = "2026-01-01 open Assets:A\n2026-01-01 open Equity:Start\n2026-01-02 * \"Fund\"\n  Assets:A 10 EUR\n  Assets:A 12 USD\n  Equity:Start\n";
    let export = print(source);
    assert_eq!(export, print(&export));
    let change = |s: &str| s.replace("10 EUR", "15 EUR").replace("-15 EUR", "-10 EUR");
    assert_eq!(print(&change(source)), print(&change(&export)));
}

#[test]
fn a_zero_gain_can_become_nonzero_after_a_correction() {
    let source = rustledger_loader::assign_event_ids(&TRADES.replace("40 EUR", "10 EUR")).unwrap();
    let earlier =
        "\n2026-01-01T10:00:00Z * \"Older\"\n  Assets:Broker 1 BTC {8 EUR}\n  Assets:Cash\n";
    for book in [
        source.clone(),
        source.replace("  Income:Gains\n", "  Income:Gains EUR\n"),
    ] {
        let corrected = print(&format!("{}{earlier}", print(&book)));
        assert!(corrected.contains("-2 EUR"), "{corrected}");
        assert_eq!(corrected, print(&format!("{book}{earlier}")));
    }
}

#[test]
fn acquisition_date_provenance_survives_edits() {
    for timed in [false, true] {
        for explicit in [false, true] {
            let time = if timed { "T09:00:00Z" } else { "" };
            let date = if explicit { ", 2026-01-02" } else { "" };
            let source = MOVEMENT
                .replace("2026-01-02T10:", "2026-01-03T10:")
                .replace("2026-01-02T09:00:00Z", &format!("2026-01-02{time}"))
                .replace("\"First\"\n", "\"First\"\n  event_id: \"permanent\"\n")
                .replace("{10 EUR}", &format!("{{10 EUR{date}}}"))
                .replace("1.5 BTC", "1 BTC")
                .replace("60 EUR", "40 EUR");
            let source = rustledger_loader::assign_event_ids(&source).unwrap();
            let edit = |s: &str| {
                s.replace("2026-01-02T09:", "2026-01-05T09:")
                    .replace("2026-01-02 * \"First\"", "2026-01-05 * \"First\"")
            };
            let expected = print(&edit(&source));
            assert!(
                expected.contains(if explicit { "-30 EUR" } else { "-20 EUR" }),
                "{expected}"
            );
            assert_eq!(print(&edit(&print(&source))), expected);
            assert_eq!(print(&expected), expected);
        }
    }
}

#[test]
fn csv_row_identity_survives_unknown_and_corrected_zones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.bean");
    let csv = "Date,Description,Amount\n2026-01-02 00:00:00.000000001,Fill,10\n";
    let import = |data: &str, zone: Option<&str>, existing: bool| {
        let mut args = vec![
            "--date-format",
            "%Y-%m-%d %H:%M:%S%.f",
            "--narration-column",
            "Description",
        ];
        if let Some(zone) = zone {
            args.extend(["--timezone", zone]);
        }
        if existing {
            args.extend(["--existing", path.to_str().unwrap()]);
        }
        run(data, "extract", &args, true)
    };
    for zone in [None, Some("UTC")] {
        let old = import(csv, zone, false);
        assert!(old.contains("event_id:"), "{old}");
        std::fs::write(
            &path,
            format!("2026-01-01 open Assets:Bank:Checking\n2026-01-01 open Income:Unknown\n{old}"),
        )
        .unwrap();
        for next in [None, Some("UTC"), Some("Europe/Vienna")] {
            assert!(!import(csv, next, true).contains("Fill"));
        }
        let other = import(&csv.replace("000000001", "000000002"), zone, true);
        assert!(other.contains("000000002"), "{other}");
        if zone.is_none() {
            let legacy = old
                .lines()
                .filter(|l| !l.contains("event_id:"))
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(&path, format!("2026-01-01 open Assets:Bank:Checking\n2026-01-01 open Income:Unknown\n{legacy}\n")).unwrap();
            assert!(!import(csv, Some("Europe/Vienna"), true).contains("Fill"));
            assert!(import(&csv.replace("000000001", "000000002"), None, true).contains("Fill"));
        }
    }
}

#[test]
fn explicit_local_acquisition_day_survives_a_utc_day_change() {
    let source = rustledger_loader::assign_event_ids(
        &TRADES
            .replace(
                "2026-01-02T09:00:00.123456789Z",
                "2026-01-02T00:15:00+02:00",
            )
            .replace("10 EUR}", "10 EUR, 2026-01-02}")
            .replace("2026-01-02T11:", "2026-01-06T11:"),
    )
    .unwrap();
    let exported = print(&source);
    assert_eq!(print(&exported), exported);
    let corrected = |s: &str| {
        s.replace("2026-01-02T00:", "2026-01-05T00:")
            .replace("2026-01-01 * \"First\"", "2026-01-04 * \"First\"")
    };
    assert_eq!(print(&corrected(&source)), print(&corrected(&exported)));
}

#[test]
fn short_cover_requires_explicit_lot_intent() {
    for method in ["FIFO", "LIFO", "STRICT", "AVERAGE"] {
        let src = format!(
            r#"2026-01-01 open Assets:A BTC "{method}"
2026-01-01 open Assets:Cash EUR
2026-01-01 open Income:Gains EUR
2026-01-02T10:00:00Z * "Short"
  Assets:A -1 BTC {{10 EUR}}
  Assets:Cash
2026-01-03T10:00:00Z * "Cover"
  Assets:A 1 BTC @ 40 EUR
  Assets:Cash -40 EUR
  Income:Gains
"#
        );
        run(&src, "check", &[], false);
        run(&src, "report", &["capgains"], false);
        let covered = src.replace("BTC @", "BTC {} @");
        assert!(run(&covered, "report", &["capgains"], true).contains("-30 EUR"));
        run(
            &src.replace(
                "40 EUR\n  Assets:Cash",
                "40 EUR\n    allow_uncosted: TRUE\n  Assets:Cash",
            ),
            "check",
            &[],
            true,
        );
    }
}

#[test]
fn transfer_fees_need_financial_funding_accounts() {
    let book = format!(
        "{CASH}2026-01-01 open Assets:Old EUR\n2026-01-01 open Expenses:Fees EUR\n2026-01-03 * \"Fund\"\n  Assets:Old 20 EUR\n  Assets:A -20 EUR\n{SEND}  Assets:Old -1 EUR\n  Expenses:Fees 1 EUR\n"
    );
    for src in [book.clone(), print(&book)] {
        run(&src, "check", &[], true);
        for root in ["Expenses", "Income", "Equity"] {
            run(
                &src.replace("Assets:Old", &format!("{root}:Old")),
                "check",
                &[],
                false,
            );
        }
    }
}

#[test]
fn invalid_transfer_accounts_block_reports_and_queries() {
    for invalid in [
        "2026-02-01 close Assets:A\n",
        "2026-01-01 open Assets:Transit BTC\n",
        "2026-01-01 open Assets:Transit\n2027-01-01 close Assets:Transit\n",
    ] {
        let src = format!("{CASH}{invalid}{SEND}");
        run(&src, "check", &[], false);
        run(&src, "report", &["balances"], false);
        run(&src, "query", &["PRINT"], false);
    }
}

#[test]
fn numbered_selectors_survive_historical_edits() {
    for transfer in [false, true] {
        let src = if transfer {
            MOVEMENT
                .replace("1.5 BTC", "1 BTC")
                .replace("60 EUR", "40 EUR")
                .replace("Assets:A -1 BTC", "Assets:A -1 BTC {10 EUR, 2026-01-02}")
        } else {
            TRADES.replace("{}", "{10 EUR, 2026-01-02}")
        };
        let src = src
            .replace("2026-01-02T11:", "2027-01-04T11:")
            .replace("2027-01-01T11:", "2027-01-04T11:")
            .replace("\"First\"\n", "\"First\"\n  event_id: \"a\"\n")
            .replace("\"Second\"\n", "\"Second\"\n  event_id: \"b\"\n");
        let later = |s: &str| {
            s.replace("2026-01-02T09:00:00", "2026-01-05T09:00:00")
                .replace("2026-01-02 * \"First\"", "2026-01-05 * \"First\"")
        };
        let src = src.split("2026-01-02T09:00:00Z price").next().unwrap();
        run(&later(src), "check", &[], false);
        run(&later(&print(src)), "check", &[], false);
        let same = src.replace("20 EUR", "10 EUR");
        let saved = print(&same);
        assert_eq!(print(&saved), saved);
        let gains = |s: &str| run(s, "report", &["capgains"], true);
        assert_eq!(gains(&later(&same)), gains(&later(&saved)));
    }
}

#[test]
fn none_cannot_supply_a_fictitious_basis() {
    let source = MOVEMENT
        .split("2026-12-31T")
        .next()
        .unwrap()
        .replacen("FIFO", "NONE", 1);
    let send = "2026-03-01 * \"Send\"\n  transfer_id: \"s\"\n  Assets:A -1 BTC {30 EUR}\n  Assets:B 1 BTC\n";
    for cmd in ["check", "query"] {
        run(
            &format!("{source}{send}"),
            cmd,
            if cmd == "query" { &["PRINT"] } else { &[] },
            false,
        );
    }
    run(
        &format!(
            "{}{SEND}",
            CASH.replace("open Assets:A", "open Assets:A EUR \"NONE\"")
        ),
        "check",
        &[],
        true,
    );
}

#[test]
fn uncosted_transfers_use_only_uncosted_inventory() {
    let source = MOVEMENT
        .split("2026-12-31T")
        .next()
        .unwrap()
        .replace("{20 EUR}", "@ 20 EUR");
    let send = "2026-03-01 * \"Send\"\n  transfer_id: \"s\"\n  received: 2026-03-02\n  Assets:A -1 BTC\n    allow_uncosted: TRUE\n  Assets:B 1 BTC\n";
    let src = format!("{source}{send}");
    let saved = print(&src);
    assert!(
        !saved
            .split("\"Send\"")
            .skip(1)
            .any(|s| s.contains("{10 EUR")),
        "{saved}"
    );
    assert_eq!(print(&saved), saved);
    run(
        &src.replace("1 BTC\n    allow", "2 BTC\n    allow")
            .replace("Assets:B 1 BTC", "Assets:B 2 BTC"),
        "check",
        &[],
        false,
    );
}

#[test]
fn generated_transit_open_tracks_earlier_departures() {
    let book = format!("{CASH}{SEND}");
    let earlier = SEND
        .replace("one", "two")
        .replace("80 EUR", "1 EUR")
        .replace("2026-12-31", "2026-02-01")
        .replace("2027-01-02", "2026-02-02");
    let both = print(&format!("{}{earlier}", print(&book)));
    assert!(both.contains("2026-02-01 open Assets:Transit"));
    assert_eq!(print(&both), both);
    let explicit = print(&format!("2026-12-01 open Assets:Transit\n{book}"));
    run(&format!("{explicit}{earlier}"), "check", &[], false);
}

#[test]
fn csv_remapping_cannot_emit_a_duplicate_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.bean");
    let csv = "Date,Description,Amount\n2026-01-02 00:00:00.000000001,Fill,10\n";
    for zone in [false, true] {
        let mut args = vec![
            "--date-format",
            "%Y-%m-%d %H:%M:%S%.f",
            "--narration-column",
            "Description",
        ];
        if zone {
            args.extend(["--timezone", "UTC"]);
        }
        let old = run(csv, "extract", &args, true);
        std::fs::write(
            &path,
            format!("2026-01-01 open Assets:Bank:Checking\n2026-01-01 open Income:Unknown\n{old}"),
        )
        .unwrap();
        args.extend(["--existing", path.to_str().unwrap()]);
        for extra in [vec!["--invert-sign"], vec!["--currency", "EUR"]] {
            let msg = run(csv, "extract", &[args.clone(), extra].concat(), false);
            assert!(msg.contains("event_id"), "{msg}");
        }
    }
}

#[test]
fn execution_fields_require_a_transaction_or_price_header() {
    for field in [
        "executed_at: \"2026-01-02T20:00:00Z\"",
        "execution_sequence: 42",
        "execution_id: \"trade\"",
        "event_id: \"e\"",
    ] {
        run(
            &format!("{CASH}2026-01-02 balance Assets:A 0 EUR\n  {field}\n"),
            "check",
            &[],
            false,
        );
        run(
            &CASH.replace(
                "100 EUR\n  Equity",
                &format!("100 EUR\n    {field}\n  Equity"),
            ),
            "query",
            &["PRINT"],
            false,
        );
    }
}

#[test]
fn split_numbered_costs_rebook_as_one_selector() {
    let source = MOVEMENT
        .split("2026-12-31T")
        .next()
        .unwrap()
        .replace("{20 EUR}", "{10 EUR}");
    for spec in ["{10 EUR}", "{{20 EUR}}", "{5 # 10 EUR}"] {
        let saved = print(&format!(
            "{source}2026-03-01 * \"Send\"\n  transfer_id: \"s\"\n  Assets:A -2 BTC {spec}\n  Assets:B 2 BTC\n"
        ));
        assert_eq!(print(&saved), saved);
        assert!(saved.contains("selector_number") || saved.contains("selector_total"));
    }
}

#[test]
fn uncosted_fee_cannot_consume_the_remaining_costed_lot() {
    let source = MOVEMENT.split("2026-12-31T").next().unwrap();
    let src = format!(
        "{source}2026-01-01 open Expenses:Fees\n2026-01-03T10:00:00Z * \"Other\"\n  Assets:A 1 BTC @ 30 EUR\n  Assets:Cash\n2026-03-01 * \"Move\"\n  transfer_id: \"s\"\n  Assets:A -1 BTC\n  Assets:B 1 BTC\n  Assets:A -1 BTC\n    allow_uncosted: TRUE\n  Expenses:Fees 1 BTC\n"
    );
    let saved = print(&src);
    assert_eq!(print(&saved), saved);
    assert!(!saved.split("\"Move\"").nth(1).unwrap().contains("{20 EUR"));
    run(
        &src.replace("1 BTC\n    allow", "2 BTC\n    allow")
            .replace("Expenses:Fees 1 BTC", "Expenses:Fees 2 BTC"),
        "check",
        &[],
        false,
    );
}

#[test]
fn overlapping_transit_positions_keep_independent_bases() {
    let source = MOVEMENT
        .split("2026-12-31T")
        .next()
        .unwrap()
        .replace("{20 EUR}", "@ 20 EUR");
    let saved = print(&format!(
        r#"{source}2026-02-01 * "First in transit"
  transfer_id: "first"
  received: "pending"
  Assets:A -1 BTC
  Assets:B 1 BTC
2026-03-01 * "Second in transit"
  transfer_id: "second"
  received: 2026-03-02
  Assets:A -1 BTC
    allow_uncosted: TRUE
  Assets:B 1 BTC
"#
    ));
    assert_eq!(print(&saved), saved);
    assert!(
        !saved
            .split("\"Second in transit\"")
            .skip(1)
            .any(|s| s.contains("{10 EUR"))
    );
}

#[test]
fn transit_debit_recomputes_uncosted_intent_after_a_basis_correction() {
    let source = MOVEMENT
        .split("2026-01-02T10:")
        .next()
        .unwrap()
        .replace("\"First\"", "\"First\"\n  event_id: \"fill\"")
        .replace("{10 EUR}", "@ 10 EUR");
    let book = format!(
        "{source}2026-03-01 * \"Send\"\n  transfer_id: \"s\"\n  received: 2026-03-02\n  Assets:A -1 BTC\n  Assets:B 1 BTC\n"
    );
    let corrected = |s: &str| s.replace("@ 10 EUR", "{10 EUR}");
    assert_eq!(print(&corrected(&book)), print(&corrected(&print(&book))));
}

#[test]
fn same_instant_receipt_precedes_fifo_sale_regardless_of_ids() {
    let source = MOVEMENT.split("2026-01-02T10:").next().unwrap();
    for received in ["", "  received: \"2026-01-03T11:00:00+01:00\"\n"] {
        for sale in ["a", "z"] {
            let journal = format!(
                r#"{source}2026-01-02T10:00:00Z * "Existing"
  Assets:B 1 BTC {{70 EUR}}
  Assets:Cash
2026-01-03T10:00:00Z * "Sale"
  event_id: "{sale}"
  Assets:B -1 BTC {{}} @ 100 EUR
  Assets:Cash 100 EUR
  Income:Gains
2026-01-03T10:00:00Z * "Move"
  transfer_id: "move"
{received}  Assets:A -1 BTC
  Assets:B 1 BTC
"#
            );
            let export = print(&journal);
            assert!(
                export.find("\"Move\"") < export.find("\"Sale\""),
                "{export}"
            );
            assert_eq!(print(&export), export);
            for input in [&journal, &export] {
                let report = run(input, "report", &["capgains", "-f", "json"], true);
                let data: serde_json::Value = serde_json::from_str(&report).unwrap();
                assert_eq!(data["disposals"][0]["gain"], "90", "{report}");
            }
        }
    }
}

#[test]
fn same_instant_chain_keeps_earlier_funding() {
    let book = format!(
        r#"{CASH}2026-01-01 open Assets:C
2026-02-01T10:00:00Z * "Deposit"
  event_id: "a"
  Assets:A 10 EUR
  Equity:Start
2026-02-01T10:00:00Z * "Forward"
  transfer_id: "b"
  Assets:B -110 EUR
  Assets:C 110 EUR
2026-02-01T10:00:00Z * "Move"
  transfer_id: "c"
  Assets:A -110 EUR
  Assets:B 110 EUR
"#
    );
    let export = print(&book);
    assert_eq!(print(&export), export);
    assert!(export.find("\"Move\"") < export.find("\"Forward\""));
}

#[test]
fn explicit_empty_transfer_and_fee_selectors_survive_corrections() {
    let head = MOVEMENT.split("2026-01-02T").next().unwrap();
    let corrected = format!(
        "{head}2026-01-01 open Expenses:Fees\n2026-01-02 * \"Fund\"\n  Assets:A 2 BTC\n  Assets:Cash\n"
    );
    for received in ["", "  received: 2026-03-02\n", "  received: \"pending\"\n"] {
        for (selector, fee) in [
            (" {}", ""),
            ("", "  Assets:A -1 BTC {}\n  Expenses:Fees 1 BTC\n"),
        ] {
            let book = format!(
                "{head}2026-01-01 open Expenses:Fees\n2026-01-02 * \"Fund\"\n  Assets:A 2 BTC {{10 EUR}}\n  Assets:Cash\n2026-03-01 * \"Send\"\n  transfer_id: \"s\"\n{received}  Assets:A -1 BTC{selector}\n  Assets:B 1 BTC\n{fee}"
            );
            let export = print(&book);
            assert_eq!(export, print(&export));
            for input in [&book, &export] {
                let tail = &input[input.find("2026-03-01").unwrap()..];
                let error = run(&format!("{corrected}{tail}"), "check", &[], false);
                assert!(error.contains("insufficient costed inventory"), "{error}");
            }
        }
    }
}

#[test]
fn misplaced_settlement_is_a_located_json_error() {
    for field in [
        "received: \"pending\"",
        "transfer_id: \"x\"",
        "returned_at: 2027-01-01",
        "transfer_receipt: \"id\"",
    ] {
        let bad = format!(
            "{CASH}{}    {field}\n",
            SEND.replace("  received: \"2027-01-02T12:00:00Z\"\n", "")
        );
        let error = run(&bad, "check", &["-f", "json", "--show-summary"], false);
        let data: serde_json::Value = serde_json::from_str(&error).unwrap();
        assert_eq!(data["diagnostics"][0]["line"], CASH.lines().count() + 1);
        assert_eq!(data["diagnostics"][0]["code"], "BOOK");
        assert_eq!(data["rule_summary"]["BOOK"], 1);
        assert_eq!(data["validate_error_count"], 1);
        for directive in ["price BTC 1 EUR", "balance Assets:B 0 EUR"] {
            run(
                &format!("{CASH}2026-02-02 {directive}\n  {field}\n"),
                "check",
                &[],
                false,
            );
        }
    }
}

#[test]
fn missing_receipts_report_a_stable_departure() {
    let second = SEND
        .replace("one", "two")
        .replace("80 EUR", "10 EUR")
        .replace("10:00:00Z", "11:00:00Z");
    let export = print(&format!("{CASH}{SEND}{second}"));
    let broken = export.split("2027-01-02 *").next().unwrap();
    let first = broken
        .lines()
        .position(|l| l.contains("* \"Send\""))
        .unwrap()
        + 1;
    for _ in 0..5 {
        let error = run(broken, "check", &["-f", "json"], false);
        let data: serde_json::Value = serde_json::from_str(&error).unwrap();
        assert_eq!(data["diagnostics"][0]["line"], first, "{error}");
    }
}

fn without_transfer_key(export: &str) -> String {
    export
        .lines()
        .filter(|l| !l.trim_start().starts_with("transfer_key:"))
        .map(|line| format!("{line}\n"))
        .collect()
}

#[test]
fn legacy_movements_obey_receipt_order_and_endpoint_checks() {
    let source = MOVEMENT
        .replace("  received: \"2026-12-31T22:30:00Z\"\n", "")
        .replace(
            "2027-01-01T11:00:00Z * \"Sale\"",
            "2026-12-31T21:30:00Z * \"Sale\"\n  event_id: \"a\"",
        )
        .replace("Assets:A 1 BTC {20 EUR}", "Assets:B 1 BTC {70 EUR}")
        .replace("1.5 BTC", "1 BTC")
        .replace("60 EUR", "40 EUR");
    let export = print(&source);
    let legacy = without_transfer_key(&export);
    assert_ne!(export, legacy);
    assert_eq!(print(&legacy), export);
    let args = ["capgains", "-f", "json"];
    for book in [&source, &legacy, &export] {
        let gains: serde_json::Value =
            serde_json::from_str(&run(book, "report", &args, true)).unwrap();
        assert_eq!(gains["disposals"][0]["gain"], "30");
    }
    let missing = without_transfer_key(&print(&format!("{CASH}{SEND}")))
        .replace("Assets:B", "Assets:Missing")
        .replace("open Assets:Missing", "open Assets:B");
    assert!(run(&missing, "check", &["-f", "json"], false).contains("BOOK"));
    run(&missing, "report", &["balances"], false);
    for ledger in [
        MOVEMENT.to_owned(),
        format!("{CASH}{SEND}"),
        format!("{CASH}{}", SEND.replace("received:", "returned_at:")),
    ] {
        let current = print(&ledger);
        let old = without_transfer_key(&current);
        assert_ne!(old, current);
        assert_eq!(print(&old), current);
    }
}

#[test]
fn fresh_transfers_cannot_import_replay_instructions() {
    for key in [
        "transfer_key",
        "transfer_via",
        "transfer_source",
        "transfer_destination",
        "transfer_return",
        "transfer_receipt",
        "transfer_received",
        "transfer_pending",
        "inferred_transfer_lots",
        "selector_number",
        "selector_total",
        "selector_currency",
        "selector_label",
        "selector_date",
        "selector_empty",
        "inferred_lot",
        "inferred_date",
        "inferred_units",
        "inferred_extra",
        "inferred_currency",
        "source_cost_date",
    ] {
        let raw = if key.starts_with("transfer_") || key == "inferred_transfer_lots" {
            SEND.replace("  received:", &format!("  {key}: Assets:A\n  received:"))
        } else {
            SEND.replace("  Assets:B", &format!("    {key}: 70\n  Assets:B"))
        };
        let src = format!("{CASH}{raw}");
        let msg = run(&src, "check", &["-f", "json"], false);
        assert!(msg.contains(key) && msg.contains("BOOK"), "{msg}");
        assert!(rustledger_loader::assign_event_ids(&src).is_err());
    }
}

#[test]
fn missing_include_survives_fatal_timeline_error_and_rule_filters() {
    let src = format!("include \"missing-file.bean\"\n{CASH}{SEND}").replace("100 EUR", "1 EUR");
    for hidden in [false, true] {
        let mut args = vec!["-f", "json", "--show-summary"];
        if hidden {
            args.extend(["--exclude-rules", "BOOK"]);
        }
        let result: serde_json::Value =
            serde_json::from_str(&run(&src, "check", &args, false)).unwrap();
        assert_eq!(result["error_count"], 2, "{result}");
        assert_eq!(result["parse_error_count"], 1, "{result}");
        assert_eq!(result["validate_error_count"], 1, "{result}");
        assert_eq!(result["rule_summary"]["E0001"], 1);
        assert_eq!(result["diagnostics"][0]["line"], 1);
        assert_eq!(
            result["diagnostics"].as_array().unwrap().len(),
            if hidden { 1 } else { 2 }
        );
        if !hidden {
            assert_eq!(result["diagnostics"][1]["code"], "BOOK");
        }
    }
}

#[test]
fn extensions_cannot_invent_executions_or_rewrite_transfer_routes_and_gains() {
    let effective = r#"plugin "effective_date"
2024-01-01 open Income:Consulting EUR
2024-01-01 open Assets:Receivable EUR
2025-01-15T16:00:00Z * "Invoice"
  event_id: "invoice-1"
  Income:Consulting -1000 EUR
    effective_date: 2026-02-15
  Assets:Receivable 1000 EUR
"#;
    let forecast = format!(
        "plugin \"forecast\"\n{CASH}2026-12-01T10:00:00Z # \"Rent [MONTHLY REPEAT 3 TIMES]\"\n  event_id: \"r\"\n  Assets:A -10 EUR\n  Assets:B 10 EUR\n"
    );
    let repeated_transfer = format!(
        "plugin \"forecast\"\n{}",
        MOVEMENT.replace("* \"Move\"", "# \"Move [MONTHLY REPEAT 3 TIMES]\"")
    );
    let rename = "plugin \"rename_accounts\" \"{'Assets:B$': 'Assets:Renamed'}\"\n";
    for book in [
        effective.to_string(),
        forecast,
        repeated_transfer,
        format!("{rename}{MOVEMENT}"),
        format!("{rename}{}", print(MOVEMENT)),
    ] {
        assert!(run(&book, "check", &["-f", "json"], false).contains("PLUGIN_WRITE"));
        for args in [
            vec!["balances"],
            vec!["balances", "--timezone", "UTC"],
            vec!["capgains"],
        ] {
            assert!(run(&book, "report", &args, false).contains("read-only"));
        }
        run(&book, "query", &["PRINT", "--no-errors"], false);
    }
}

#[test]
fn sale_cannot_acquire_a_selector_on_reload() {
    for hint in [
        "selector_number: 20",
        "selector_total: 20",
        "selector_date: 2026-01-02",
        "selector_currency: EUR",
        "selector_label: \"old\"",
        "selector_empty: TRUE",
        "inferred_lot: 0",
    ] {
        let src = TRADES.replace("{} @ 40 EUR", &format!("{{}} @ 40 EUR\n    {hint}"));
        for (command, args) in [
            ("check", &[][..]),
            ("query", &["PRINT"][..]),
            ("report", &["capgains"][..]),
        ] {
            let error = run(&src, command, args, false);
            assert!(error.contains("inferred_lot"), "{error}");
        }
    }
    let booked = print(&TRADES.replace("{} @", "{20 EUR} @"));
    assert_eq!(print(&booked), booked);
}

#[test]
fn transit_preserves_individual_lots_even_with_a_pooled_default() {
    for method in ["AVERAGE", "NONE"] {
        let src = format!("2026-01-01 open Assets:Transit BTC \"{method}\"\n{MOVEMENT}");
        let error = run(&src, "check", &["-f", "json"], false);
        assert!(error.contains("individual lot matching"), "{error}");
    }
    let src = format!(
        "option \"booking_method\" \"AVERAGE\"\n2026-01-01 open Assets:Transit BTC\n{MOVEMENT}"
    );
    let booked = print(&src);
    assert_eq!(print(&booked), booked);
}

#[test]
fn failed_departure_does_not_blame_the_receipt_or_hide_an_earlier_error() {
    let src = MOVEMENT
        .split("2027-01-01")
        .next()
        .unwrap()
        .replace("1.5 BTC", "2 BTC");
    let fee =
        format!("2026-01-01 open Expenses:Fees\n{src}  Assets:A -1 BTC\n  Expenses:Fees 1 BTC\n");
    let error = run(&fee, "check", &["-f", "json"], false);
    assert!(
        error.contains("insufficient BTC inventory in Assets:A"),
        "{error}"
    );
    let bad = src
        .replace(
            "2026-12-31T21",
            "2026-05-01 * \"bad sale\"\n  Assets:A -1 BTC {99 EUR}\n  Assets:Cash\n2026-12-31T21",
        )
        .replace("2 BTC", "3 BTC");
    let error = run(&bad, "check", &["-f", "json"], false);
    assert!(error.contains("E4001") && error.contains("BOOK"), "{error}");
}

#[test]
fn same_instant_quotes_cannot_change_fifo_and_elisions_wait_for_receipts() {
    let source = r#"2024-01-01 open Assets:A BTC "FIFO"
2024-01-01 open Assets:B BTC "FIFO"
2024-01-01 open Assets:Cash EUR
2024-01-01 open Income:Gain EUR
2025-01-01 * "First"
  Assets:A 1 BTC {10 EUR}
  Assets:Cash
2025-01-02 * "Second"
  Assets:B 1 BTC {70 EUR}
  Assets:Cash
2025-01-03T10:00:00Z * "Sale"
  execution_sequence: 1
  Assets:B -1 BTC {} @ 100 EUR
  Assets:Cash 100 EUR
  Income:Gain
2025-01-03T10:00:00Z price BTC 90 EUR
  execution_sequence: 2
2025-01-03T10:00:00Z * "Move"
  execution_sequence: 3
  transfer_id: "m"
  Assets:A -1 BTC
  Assets:B 1 BTC
"#;
    let inferred = source
        .replace("-1 BTC {}", "BTC {10 EUR}")
        .replace("  Income:Gain\n", "  Income:Gain -90 EUR\n");
    for journal in [source, &inferred] {
        let booked = print(journal);
        assert!(
            booked.find("\"Move\"").unwrap() < booked.find("\"Sale\"").unwrap(),
            "{booked}"
        );
        assert!(booked.contains("-90 EUR"), "{booked}");
        assert_eq!(print(&booked), booked);
    }
}

#[test]
fn unrelated_cash_pad_preserves_btc_fee_diagnostic() {
    let s = r#"2024-01-01 open Assets:Cash
2024-01-01 open Equity:Start
2024-01-01 open Assets:A BTC "FIFO"
2024-01-01 open Assets:B BTC
2024-01-01 open Expenses:Fees
2024-01-02 pad Assets:Cash Equity:Start
2024-01-03 balance Assets:Cash 0 EUR
2025-01-01 * "Buy"
  Assets:A 1 BTC {10 EUR}
  Assets:Cash
2025-01-02 * "Move"
  transfer_id: "m"
  received: 2025-01-03
  Assets:A -1 BTC
  Assets:B 1 BTC
  Assets:A -1 BTC
  Expenses:Fees 1 BTC
"#;
    let message = run(s, "check", &["-f", "json"], false);
    assert!(
        message.contains("insufficient BTC inventory in Assets:A") && !message.contains("E4001"),
        "{message}"
    );
}

#[test]
fn infer_one_withdrawal_after_rejoining_multiple_lots() {
    let source = r#"2024-01-01 open Assets:B BTC "FIFO"
2024-01-01 open Assets:Cash EUR
2024-01-01 open Income:Gain EUR
2025-01-01T10:00:00Z * "a"
  Assets:B 1 BTC {10 EUR}
  Assets:Cash
2025-01-01T10:00:00.000000001Z * "b"
  Assets:B 1 BTC {10 EUR}
  Assets:Cash
2025-01-03T10:00:00Z * "sale"
  Assets:B BTC {10 EUR} @ 100 EUR
  Assets:Cash 200 EUR
  Income:Gain -180 EUR
"#;
    let booked = print(source);
    assert_eq!(booked.matches("inferred_units: -1 BTC").count(), 2);
    assert_eq!(print(&booked), booked);
    let corrected = booked
        .replace("200 EUR", "100 EUR")
        .replace("-180 EUR", "-90 EUR");
    let new = print(&corrected);
    assert_eq!(new.matches("inferred_units: -1 BTC").count(), 1);
    assert_eq!(print(&new), new);
}

#[test]
fn acquisition_origin_must_belong_to_the_acquiring_execution() {
    let source = TRADES
        .replace("1 BTC {10 EUR}", "1 BTC {10 EUR, 2026-01-02}")
        .replace("\"First\"\n", "\"First\"\n  event_id: \"original\"\n");
    let corrected = print(&source).replace("09:00:00.123456789Z", "10:30:00Z");
    assert!(
        print(&corrected)
            .lines()
            .any(|line| line.contains("Income:Gains") && line.contains("-20 EUR"))
    );
    let stale = corrected.replace("event_id: \"original\"", "event_id: \"different\"");
    for (command, args) in [
        ("check", &[][..]),
        ("query", &["BALANCES"][..]),
        ("report", &["capgains"][..]),
    ] {
        let diagnostic = run(&stale, command, args, false);
        assert!(diagnostic.contains("lot_origin disagrees"), "{diagnostic}");
    }
}

#[test]
fn ordinary_link_does_not_impose_transfer_timing() {
    let src = r#"2024-01-01 open Assets:A
2024-01-01 open Equity:Start
2025-01-02 * "regular" ^xfer-unrelated
  Assets:A 2 BTC
  Equity:Start -2 BTC
2025-01-02T15:00:00Z * "reference" ^xfer-unrelated
  Assets:A 2 BTC
  Equity:Start -2 BTC
"#;
    let booked = print(src);
    assert_eq!(booked.matches("^xfer-unrelated").count(), 2);
    assert_eq!(print(&booked), booked);
    assert!(!booked.contains("transfer_key"));
}

#[test]
fn transit_is_reserved_before_the_first_transfer() {
    let src = "2024-01-01 open Assets:Transit\n2024-01-01 open Equity:Start\n";
    for body in [
        "2025-01-01 * \"unlinked\"\n  Assets:Transit 1 BTC\n  Equity:Start -1 BTC\n",
        "2025-01-01 pad Assets:Transit Equity:Start\n2025-01-02 balance Assets:Transit 1 BTC\n",
    ] {
        let journal = format!("{src}{body}");
        for (command, args) in [("check", &[][..]), ("report", &["balances"][..])] {
            let error = run(&journal, command, args, false);
            assert!(error.contains("reserved"), "{error}");
        }
        let renamed = format!(
            "option \"name_assets\" \"Funds\"\n{}",
            journal.replace("Assets:", "Funds:")
        );
        assert!(run(&renamed, "check", &[], false).contains("reserved"));
    }
}

#[test]
fn materialized_adjustments_are_verified_before_replay() {
    let journal = r#"2024-01-01 open Assets:Cash
2024-01-01 open Equity:Start
2025-01-01 pad Assets:Cash Equity:Start
2025-01-01 P "(Padding inserted for Balance of 100 EUR for difference 100 EUR)"
  Assets:Cash 100 EUR
  Equity:Start -100 EUR
2025-01-03 balance Assets:Cash 100 EUR
"#;
    let exported = print(journal);
    assert!(!exported.contains("Padding inserted"));
    let balance = run(&exported, "report", &["balances"], true);
    assert_eq!(run(journal, "report", &["balances"], true), balance);
    assert!(balance.contains("100"));
    let edited = journal
        .replace(
            "Assets:Cash 100 EUR\n  Equity",
            "Assets:Cash 90 EUR\n  Equity",
        )
        .replace("Equity:Start -100 EUR", "Equity:Start -90 EUR");
    assert!(run(&edited, "report", &["balances"], false).contains("generated padding"));
}

#[test]
fn malformed_lot_provenance_and_split_flag_edits_are_rejected() {
    let source = print(MOVEMENT);
    assert!(source.contains("inferred_transfer_lots: TRUE"), "{source}");
    for value in ["\"true\"", "FALSE", "22"] {
        let edited = source.replace(
            "inferred_transfer_lots: TRUE",
            &format!("inferred_transfer_lots: {value}"),
        );
        let err = run(&edited, "check", &[], false);
        assert!(err.contains("inferred_transfer_lots"), "{err}");
    }
    let split = source
        .lines()
        .filter(|line| {
            line.trim_start().starts_with("Assets:A ") && line.contains('-') && line.contains("BTC")
        })
        .filter(|line| {
            line.split_whitespace()
                .nth(1)
                .is_some_and(|s| s.starts_with('-'))
        })
        .collect::<Vec<_>>();
    assert_eq!(split.len(), 2, "{source}");
    for line in split {
        let edited = source.replacen(line, &line.replace("Assets:A", "! Assets:A"), 1);
        let err = run(&edited, "check", &[], false);
        assert!(err.contains("inconsistent split"), "{err}");
    }
}

#[test]
fn id_assignment_refuses_invalid_or_reserved_ids_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("output.bean");
    for id in ["123", "\" \"", "\"xfer-789/receipt\""] {
        let input = MOVEMENT.replace(
            "2026-01-02T09:00:00Z * \"First\"",
            &format!("2026-01-02 * \"First\"\n  event_id: {id}"),
        );
        let err = run(
            &input,
            "assign-ids",
            &["--output", output.to_str().unwrap()],
            false,
        );
        assert!(err.contains("event_id"), "{err}");
        assert!(!output.exists());
    }
}

#[test]
fn print_keeps_summary_and_check_configuration() {
    let header = "option \"account_previous_balances\" \"Prior:Assets\"\noption \"account_previous_earnings\" \"Prior:Income\"\nplugin \"beancount.plugins.unique_prices\"\n";
    let text = print(&format!("{header}{TRADES}"));
    for line in header.lines() {
        assert_eq!(text.matches(line).count(), 1, "{text}");
    }
    assert_eq!(print(&text), text);
}

#[test]
fn custom_flags_round_trip_through_shared_validation() {
    for flag in ["%", "A", "Z", "#", "?", "&"] {
        let journal = format!(
            "2025-01-01 open Assets:A\n2025-01-01 open Assets:B\n2025-01-02 {flag} \"move\"\n  {flag} Assets:A 1 EUR\n  Assets:B -1 EUR\n"
        );
        let text = print(&journal);
        assert!(text.contains(&format!("{flag} Assets:A")), "{text}");
        assert_eq!(print(&text), text);
    }
}

const RECEIPT_ORDER: &str = r#"2024-01-01 open Assets:A BTC "FIFO"
2024-01-01 open Assets:B BTC "FIFO"
2024-01-01 open Assets:Cash EUR
2024-01-01 open Income:Gain EUR
2025-01-01T10:00:00Z * "older lot"
  Assets:A 1 BTC {10 EUR}
  Assets:Cash
2025-01-02T10:00:00Z * "newer lot"
  Assets:B 1 BTC {20 EUR}
  Assets:Cash
2025-01-03T10:00:00Z * "move"
  transfer_id: "move"
  execution_sequence: 2
  Assets:A -1 BTC
  Assets:B 1 BTC
2025-01-03T10:00:00Z * "sale"
  execution_sequence: 1
  Assets:B -1 BTC {} @ 100 EUR
  Assets:Cash 100 EUR
  Income:Gain
"#;

#[test]
fn commodity_elision_preserves_receipt_dependencies_and_fifo() {
    for units in ["-1 BTC {}", "-1 {}"] {
        let source = RECEIPT_ORDER.replace("-1 BTC {}", units);
        let saved = print(&source);
        assert!(saved.contains("-90 EUR"), "{saved}");
        assert_eq!(print(&saved), saved);
        let report = run(&source, "report", &["capgains", "-f", "json"], true);
        let json: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(json["disposals"][0]["gain"], "90");
    }
}

#[test]
fn mixed_execution_check_uses_the_booked_commodity() {
    for units in ["-1 BTC {}", "-1 {}"] {
        let src = TRADES
            .replace("-1 BTC {}", units)
            .replace("T09:00:00.123456789Z", "")
            .replace("T10:00:00.123456789Z", "");
        let error = run(&src, "query", &["PRINT"], false);
        assert!(error.contains("ambiguous execution order"), "{error}");
    }
}

#[test]
fn saved_lot_origins_must_identify_the_buy_posting() {
    let source = r#"2025-01-01 open Assets:A BTC "FIFO"
2025-01-01 open Assets:Cash EUR
2025-01-01T10:00:00Z * "two"
  event_id: "trade"
  Assets:A 1 BTC {10 EUR, 2025-01-01}
  Assets:A 1 BTC {20 EUR, 2025-01-01}
  Assets:Cash
"#;
    let saved = print(source);
    assert_eq!(print(&saved), saved);
    for other in ["},99]}", "},1]}"] {
        let edit = saved.replacen("},0]}", other, 1);
        assert_ne!(saved, edit);
        for journal in [&edit, &edit.replace("T10:00:00Z", "T08:00:00Z")] {
            let message = run(journal, "query", &["PRINT"], false);
            assert!(message.contains("lot_origin"), "{message}");
        }
    }
}

#[test]
fn edited_generated_rows_are_never_silently_removed() {
    let src = r#"2025-01-01 open Assets:Bank
2025-01-01 open Equity:Start
2025-01-01 open Income:Other
2025-01-02 * "opening"
  Assets:Bank 10 USD
  Assets:Bank 30 EUR
  Equity:Start
"#;
    let saved = print(src);
    assert_eq!(print(&saved), saved);
    let at = saved.rfind("Equity:Start").unwrap();
    for change in ["Income:Other", "! Equity:Start"] {
        let edit = format!(
            "{}{}",
            &saved[..at],
            saved[at..].replacen("Equity:Start", change, 1)
        );
        let message = run(&edit, "query", &["PRINT"], false);
        assert!(message.contains("inferred_extra"), "{message}");
    }
}

#[test]
fn missing_input_and_invalid_cost_cannot_produce_gains_or_a_flattened_journal() {
    for (src, code) in [
        (format!("include \"early.bean\"\n{RECEIPT_ORDER}"), "E0001"),
        (RECEIPT_ORDER.replace("{10 EUR}", "{-10 EUR}"), "E4005"),
        (
            RECEIPT_ORDER.replace("1 BTC {10 EUR}", "0 BTC {10 EUR}"),
            "E4006",
        ),
    ] {
        let issues = run(&src, "check", &["-f", "json"], false);
        assert!(issues.contains(code), "{issues}");
        run(&src, "query", &["PRINT"], false);
        run(&src, "report", &["capgains", "-f", "json"], false);
    }
}

#[test]
fn invalid_option_currencies_block_the_snapshot_at_the_option_line() {
    for option in [
        r#"option "display_precision" "bad X:0.01""#,
        r#"option "operating_currency" "bad X""#,
        r#"option "conversion_currency" "bad X""#,
    ] {
        let src = format!("; test\n{option}\n{TRADES}");
        let result = run(&src, "check", &["-f", "json"], false);
        let json: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(json["diagnostics"][0]["code"], "E7002", "{result}");
        assert_eq!(json["diagnostics"][0]["line"], 2, "{result}");
        run(&src, "query", &["PRINT"], false);
    }
}

#[test]
fn validate_saved_fields_before_inference() {
    let source = TRADES.replace("\"First\"\n", "\"First\"\n  event_id: \"original\"\n");
    let saved = print(&source);
    let stale = saved.replace("event_id: \"original\"", "event_id: \"other\"");
    let negative = saved.replace("-1 BTC {10 EUR,", "-1 BTC {-10 EUR,");
    for (input, message) in [(stale, "lot_origin"), (negative, "E4005")] {
        assert_ne!(saved, input);
        let diagnostic = run(&input, "check", &["-f", "json"], false);
        assert!(diagnostic.contains(message), "{diagnostic}");
        run(&input, "query", &["BALANCES"], false);
        run(&input, "report", &["capgains"], false);
    }
}

#[test]
fn timed_withdrawals_must_be_funded_without_uncertain_calendar_credits() {
    let source = r#"2024-01-01 open Assets:A BTC
2024-01-01 open Assets:B BTC
2024-01-01 open Equity:Start
2024-01-01 open Expenses:Fees
2025-01-01 * "Calendar funding"
  Assets:A 1 BTC
  Equity:Start -1 BTC
2025-01-01T00:01:00Z * "Send"
  transfer_id: "cross-year"
  received: "2025-01-02T00:01:00Z"
  Assets:A -1 BTC
  Assets:B 1 BTC
"#;
    let report = [
        "balances",
        "--year",
        "2024",
        "--timezone",
        "America/New_York",
    ];
    assert!(run(source, "report", &report, false).contains("ambiguous execution order"));
    let prior = source.replace("2025-01-01 *", "2024-12-31 *");
    assert!(run(&prior, "report", &report, true).contains("Assets:Transit"));
    let funded = source.replace(
        "2025-01-01 *",
        "2024-12-30 * \"Opening\"\n  Assets:A 1 BTC\n  Equity:Start -1 BTC\n2025-01-01 *",
    );
    assert_eq!(print(&funded), print(&print(&funded)));
    let fee = format!("{funded}  Assets:A -1 BTC\n  Expenses:Fees 1 BTC\n");
    assert!(run(&fee, "check", &[], false).contains("ambiguous execution order"));
    let inferred = source.replace("Assets:A 1 BTC", "Assets:A");
    assert!(run(&inferred, "check", &[], false).contains("ambiguous execution order"));
}

#[test]
fn final_account_roots_must_be_distinct() {
    let bad = "option \"name_income\" \"Assets\"\n2024-01-01 open Assets:Bank\n";
    for args in [["income"], ["balsheet"]] {
        assert!(run(bad, "report", &args, false).contains("multiple account types"));
    }
    let swapped = format!("option \"name_assets\" \"Income\"\n{bad}");
    run(&swapped, "check", &[], true);
}

#[test]
fn duplicate_account_declarations_cannot_change_booked_history() {
    let later = format!("{TRADES}2026-03-01 open Assets:Broker BTC \"LIFO\"\n");
    assert!(print(TRADES).contains("-30 EUR"));
    for (command, args) in [("query", &["BALANCES"][..]), ("report", &["capgains"][..])] {
        assert!(run(&later, command, args, false).contains("E1002"));
        let closed = format!("{MOVEMENT}2026-06-10 close Assets:B\n2027-01-03 close Assets:B\n");
        assert!(run(&closed, command, args, false).contains("inactive transfer destination"));
        let invalid = MOVEMENT.replace(
            "Assets:B BTC \"FIFO\"",
            "Assets:B EUR\n2026-01-03 open Assets:B BTC \"FIFO\"",
        );
        assert!(run(&invalid, command, args, false).contains("does not accept BTC"));
    }
}

#[test]
fn duplicate_clock_on_transfer_preserves_prior_inventory_in_diagnostics() {
    let src=MOVEMENT.replace("2026-12-31T21:30:00Z * \"Move\"",
        "2026-12-31 * \"Move\"\n  executed_at: \"2026-12-31T21:30:00Z\"\n  executed_at: \"2026-12-31T21:31:00Z\"");
    let out = run(&src, "check", &["-f", "json"], false);
    assert!(
        out.contains("P0012")
            && out.contains("executed_at")
            && !out.contains("E4001")
            && !out.contains("panicked"),
        "{out}"
    );
}

#[test]
fn derived_lot_edits_are_checked_before_rebooking() {
    let saved = print(TRADES);
    assert!(saved.contains("lot_check:"));
    let legacy = |text: &str| {
        text.lines()
            .filter(|line| !line.trim_start().starts_with("lot_check:"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };
    assert_eq!(print(&legacy(&saved)), saved);
    for (old, new) in [
        ("inferred_lot: 0", "inferred_lot: 900"),
        ("},0]}", "},99]}"),
        ("{10 EUR,", "{55 EUR,"),
        ("evt-", "other-"),
    ] {
        let (before, after) = saved.rsplit_once(old).unwrap();
        let edited = format!("{before}{new}{after}");
        for changed in [legacy(&edited), edited] {
            assert!(
                run(&changed, "query", &["BALANCES"], false).contains("lot_origin"),
                "{changed}"
            );
        }
    }
    let corrected = saved.replacen("{10 EUR,", "{15 EUR,", 1);
    let output = print(&corrected);
    assert!(output.contains("-25 EUR"), "{output}");
    assert_eq!(print(&output), output);
    let moved = print(MOVEMENT);
    assert_eq!(print(&legacy(&moved)), moved);
    let changed = moved.replace("},0]}", "},98]}");
    assert!(run(&legacy(&changed), "check", &["-f", "json"], false).contains("lot_origin"));
    assert!(run(&changed, "check", &["-f", "json"], false).contains("lot_origin"));
}

#[test]
fn assign_ids_shares_one_namespace_for_nested_includes() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source");
    let dst = dir.path().join("saved");
    std::fs::create_dir_all(src.join("fills")).unwrap();
    let main = "2024-01-01 open Assets:A\n2024-01-01 open Equity:Start\ninclude \"index.bean\"\n";
    std::fs::write(src.join("main.bean"), main).unwrap();
    std::fs::write(src.join("index.bean"), "include \"fills/*.bean\"\n").unwrap();
    let fill = "2025-01-01T10:00:00Z * \"fill\"\n  Assets:A 1 EUR\n  Equity:Start\n";
    for f in ["fills/a.bean", "fills/b.bean"] {
        std::fs::write(src.join(f), fill).unwrap();
    }
    let save = || {
        Command::new(env!("CARGO_BIN_EXE_rledger"))
            .args(["assign-ids", "--all-files"])
            .arg(src.join("main.bean"))
            .arg("--output")
            .arg(&dst)
            .output()
            .unwrap()
    };
    let result = save();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_ne!(
        std::fs::read_to_string(dst.join("fills/a.bean")).unwrap(),
        std::fs::read_to_string(dst.join("fills/b.bean")).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(src.join("fills/a.bean")).unwrap(),
        fill
    );
    assert_eq!(
        std::fs::read_to_string(dst.join("main.bean")).unwrap(),
        main
    );
    assert!(!save().status.success());
    let check = Command::new(env!("CARGO_BIN_EXE_rledger"))
        .arg("check")
        .arg(dst.join("main.bean"))
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "{}",
        String::from_utf8_lossy(&check.stderr)
    );
}

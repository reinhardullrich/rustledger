//! `sum(position)` over an AVERAGE account is realized through booking, the
//! way `BALANCES` realizes it (#2394).
//!
//! It used to sum the postings and pool every cost-bearing lot of the
//! commodity. A sale is a negative lot in that sum, and so is a short, so on
//! an account holding a long and a short the pool netted one into the other
//! and printed a lot nobody held. Python beancount has no AVERAGE booking
//! (`AVERAGE method is not supported`), so the reference here is rledger's
//! own `BALANCES`, which realizes through `BookingEngine::replay_transaction`.

use rustledger_booking::BookingEngine;
use rustledger_core::{BookingMethod, Directive, Number};
use rustledger_query::{Executor, Value, parse};
use std::str::FromStr;

/// Parse `source` and book it the way the loader does, with `default` for
/// accounts that declare no method.
fn booked(source: &str, default: BookingMethod) -> Vec<Directive> {
    let parsed = rustledger_parser::parse(source);
    assert!(
        parsed.errors.is_empty(),
        "fixture parses: {:?}",
        parsed.errors
    );
    let mut directives: Vec<Directive> = parsed.directives.iter().map(|d| (**d).clone()).collect();
    let mut engine = BookingEngine::with_method(default);
    engine.register_account_methods(directives.iter());
    for directive in &mut directives {
        if let Directive::Transaction(txn) = directive {
            engine
                .book_interpolate_apply(txn)
                .expect("the fixture books");
        }
    }
    directives
}

/// The `X` lots of the single inventory cell in `bql`'s only row, as
/// `(units, per-unit cost)`, sorted.
fn lots(directives: &[Directive], default: BookingMethod, bql: &str) -> Vec<(Number, Number)> {
    let mut executor = Executor::new(directives);
    executor.set_booking_method(default);
    let result = executor
        .execute(&parse(bql).expect("query parses"))
        .expect("query runs");
    assert_eq!(result.rows.len(), 1, "one row for the account: {bql}");
    let inv = result.rows[0]
        .iter()
        .find_map(|v| match v {
            Value::Inventory(inv) => Some(inv.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("an inventory cell: {:?}", result.rows[0]));
    let mut lots: Vec<(Number, Number)> = inv
        .positions()
        .filter(|p| p.units.currency.as_str() == "X")
        .map(|p| {
            (
                p.units.number.clone(),
                p.cost.as_ref().expect("a lot at cost").number.clone(),
            )
        })
        .collect();
    lots.sort();
    lots
}

fn d(s: &str) -> Number {
    Number::from_str(s).expect("literal")
}

const SUM: &str = "SELECT account, sum(position) WHERE account = 'Assets:Stock' GROUP BY account";
const BALANCES: &str = "BALANCES WHERE account = 'Assets:Stock'";

/// The issue's ledger: a short at 101 and a long at 102, then a sale from
/// the long pool. The sum reported `1 X {104 USD}`, a lot the account never
/// held; booking holds `3 X {102}` and `-2 X {101}`.
#[test]
fn a_long_and_a_short_stay_two_pools() {
    let ledger = booked(
        r#"
2020-01-01 open Assets:Stock X "AVERAGE"
2020-01-01 open Assets:Cash
2020-01-01 open Income:PnL

2020-01-01 * "a short at 101 and a long at 102"
  Assets:Stock  -2 X {101 USD}
  Assets:Stock   5 X {102 USD}
  Assets:Cash  -308 USD

2020-01-05 * "sell 2 from the long pool"
  Assets:Stock  -2 X {} @ 110 USD
  Assets:Cash   220 USD
  Income:PnL
"#,
        BookingMethod::Strict,
    );
    let sum = lots(&ledger, BookingMethod::Strict, SUM);
    assert_eq!(sum, vec![(d("-2"), d("101")), (d("3"), d("102"))]);
    assert_eq!(sum, lots(&ledger, BookingMethod::Strict, BALANCES));
}

/// A posting-level `FROM` (#2414) that keeps some of an AVERAGE account's
/// postings and not others (the `Y` buy is left out): `BALANCES` is then the
/// selected postings' sum as `sum(position)` computes it, on an account
/// holding two longs, a short, and a sale from the long pool.
#[test]
fn a_partly_selected_account_is_realized_like_the_sum() {
    let ledger = booked(
        r#"
2020-01-01 open Assets:Stock "AVERAGE"
2020-01-01 open Assets:Cash
2020-01-01 open Income:PnL

2020-01-01 * "two longs and a short"
  Assets:Stock  10 X {100 USD}
  Assets:Stock  10 X {110 USD}
  Assets:Stock  -2 X {101 USD}
  Assets:Cash

2020-01-05 * "sell 2 from the long pool"
  Assets:Stock  -2 X {} @ 120 USD
  Assets:Cash   240 USD
  Income:PnL

2020-02-01 * "a buy of another commodity, which the filter leaves out"
  Assets:Stock   1 Y {200 USD}
  Assets:Cash  -200 USD
"#,
        BookingMethod::Strict,
    );
    let from = "FROM currency = 'X' AND account = 'Assets:Stock'";
    let balances = lots(&ledger, BookingMethod::Strict, &format!("BALANCES {from}"));
    assert_eq!(balances, vec![(d("-2"), d("101")), (d("18"), d("105"))]);
    assert_eq!(
        balances,
        lots(
            &ledger,
            BookingMethod::Strict,
            &format!("SELECT account, sum(position) {from} GROUP BY account")
        )
    );
}

const TWO_BUYS_ONE_SALE: &str = r#"
2020-01-01 open Assets:Stock X "AVERAGE"
2020-01-01 open Assets:Cash
2020-01-01 open Income:PnL
2020-01-01 * "b1"
  Assets:Stock  10 X {100 USD}
  Assets:Cash
2020-02-01 * "b2"
  Assets:Stock  10 X {110 USD}
  Assets:Cash
2021-01-05 * "sell"
  Assets:Stock  -14 X {} @ 120 USD
  Assets:Cash   1680 USD
  Income:PnL
"#;

/// The single-sided case the old pooling already got right, kept right.
#[test]
fn a_single_sided_pool_is_unchanged() {
    let ledger = booked(TWO_BUYS_ONE_SALE, BookingMethod::Strict);
    let sum = lots(&ledger, BookingMethod::Strict, SUM);
    assert_eq!(sum, vec![(d("6"), d("105"))]);
    assert_eq!(sum, lots(&ledger, BookingMethod::Strict, BALANCES));
}

/// AVERAGE from `option "booking_method"`, with no method on the `open`.
/// Only the open's method was read, so the sale's lot was left beside the
/// lots it sold from: `10 {100}`, `10 {110}` and `-14 {105}`.
#[test]
fn the_ledger_default_method_counts() {
    let source = TWO_BUYS_ONE_SALE.replace(" X \"AVERAGE\"", "");
    let ledger = booked(&source, BookingMethod::Average);
    let sum = lots(&ledger, BookingMethod::Average, SUM);
    assert_eq!(sum, vec![(d("6"), d("105"))]);
    assert_eq!(sum, lots(&ledger, BookingMethod::Average, BALANCES));
}

/// A WHERE that keeps a sale but not what it sold from leaves booking
/// nothing to realize: 2 units bought in 2021 cannot cover a sale of 14. The
/// plain sum stands, each posting's lot as it was booked, rather than a pool
/// netting the sale into the buy (`-12 X {103.48…}`).
#[test]
fn a_subset_booking_cannot_realize_keeps_the_plain_sum() {
    let source = TWO_BUYS_ONE_SALE.replace(
        "2021-01-05 * \"sell\"",
        "2021-01-01 * \"b3\"\n  Assets:Stock  2 X {130 USD}\n  Assets:Cash\n2021-01-05 * \"sell\"",
    );
    assert!(source.contains("b3"), "the buy is spliced in");
    let ledger = booked(&source, BookingMethod::Strict);
    let sum = lots(
        &ledger,
        BookingMethod::Strict,
        "SELECT account, sum(position) WHERE account = 'Assets:Stock' AND year = 2021 \
         GROUP BY account",
    );
    // The sale was booked at the whole pool's 2360 / 22.
    let booked_at = d("2360") / d("22");
    assert_eq!(sum, vec![(d("-14"), booked_at), (d("2"), d("130"))]);
}

#[test]
fn table_queries_replay_average_and_explicit_merges() {
    for source in [
        TWO_BUYS_ONE_SALE.to_string(),
        TWO_BUYS_ONE_SALE
            .replace("AVERAGE", "FIFO")
            .replace("{}", "{*}"),
    ] {
        for (qty, cash, remaining) in [(14, 1680, 6), (20, 2400, 0)] {
            let input = source
                .replace("-14 X", &format!("-{qty} X"))
                .replace("1680 USD", &format!("{cash} USD"));
            let ledger = booked(&input, BookingMethod::Strict);
            let expected = lots(&ledger, BookingMethod::Strict, SUM);
            assert_eq!(expected.len(), usize::from(remaining != 0));
            for sql in [
                "SELECT sum(position) FROM #postings WHERE currency = 'X'",
                "SELECT account, sum(position) FROM postings WHERE currency = 'X' GROUP BY account",
                "SELECT sum(p) FROM (SELECT position AS p WHERE currency = 'X')",
                "SELECT balance FROM postings WHERE currency = 'X' ORDER BY date DESC LIMIT 1",
                "SELECT last(balance) FROM #postings WHERE currency = 'X'",
            ] {
                assert_eq!(lots(&ledger, BookingMethod::Strict, sql), expected, "{sql}");
            }
        }
    }
}

#[test]
fn pooled_sums_replay_source_order_even_with_one_trading_date() {
    for source in [
        TWO_BUYS_ONE_SALE.to_owned(),
        TWO_BUYS_ONE_SALE
            .replace("AVERAGE", "FIFO")
            .replace("{}", "{*}"),
    ] {
        let same_day = source
            .replace("2020-02-01", "2020-01-01")
            .replace("2021-01-05", "2020-01-01");
        for input in [source, same_day] {
            let ledger = booked(&input, BookingMethod::Strict);
            for sql in [
                "SELECT sum(p) FROM (SELECT date, position AS p WHERE currency = 'X' ORDER BY date DESC)",
                "SELECT sum(p) FROM (SELECT number, position AS p FROM postings WHERE currency = 'X' ORDER BY number)",
                "SELECT sum(p) FROM (SELECT p FROM (SELECT number, position AS p WHERE currency = 'X' ORDER BY number))",
            ] {
                assert_eq!(
                    lots(&ledger, BookingMethod::Strict, sql),
                    vec![(d("6"), d("105"))],
                    "{sql}"
                );
            }
        }
    }
}

#[test]
fn unchanged_positions_keep_their_lot_context() {
    let ledger = booked(TWO_BUYS_ONE_SALE, BookingMethod::Strict);
    for sql in [
        "SELECT sum(coalesce(position, position)) WHERE currency = 'X'",
        "SELECT sum(coalesce(NULL, (position))) FROM postings WHERE currency = 'X'",
        "SELECT sum(p) FROM (SELECT coalesce(position, position) AS p WHERE currency = 'X')",
        "SELECT sum(coalesce(p, p)) FROM (SELECT position AS p WHERE currency = 'X')",
        "SELECT sum(p) FROM (SELECT coalesce(position, position) AS p FROM postings WHERE currency = 'X')",
    ] {
        assert_eq!(
            lots(&ledger, BookingMethod::Strict, sql),
            vec![(d("6"), d("105"))],
            "{sql}"
        );
    }
}

#[test]
fn stored_position_rows_keep_the_source_pool_in_a_new_executor() {
    let source = booked(TWO_BUYS_ONE_SALE, BookingMethod::Strict);
    let mut maker = Executor::new(&source);
    let expected = maker
        .execute(&parse("SELECT sum(position) WHERE currency = 'X'").unwrap())
        .unwrap();
    maker
        .execute(
            &parse("CREATE TABLE holdings AS SELECT position, balance WHERE currency = 'X'")
                .unwrap(),
        )
        .unwrap();
    maker.execute(&parse("CREATE TABLE reversed AS SELECT position, date WHERE currency = 'X' ORDER BY date DESC").unwrap()).unwrap();
    let mut reader = Executor::new(&[]);
    reader.set_created_tables(maker.take_created_tables());
    for sql in [
        "SELECT sum(position) FROM holdings",
        "SELECT sum(position) FROM reversed",
        "SELECT last(balance) FROM holdings WHERE true",
    ] {
        let result = reader.execute(&parse(sql).unwrap()).unwrap();
        assert_eq!(result.rows, expected.rows, "{sql}");
    }
}

#[test]
fn fifo_snapshots_share_unchanged_lots_and_preserve_pre_merge_rows() {
    let source = TWO_BUYS_ONE_SALE
        .replace("AVERAGE", "FIFO")
        .replace("{}", "{*}");
    let directives = booked(&source, BookingMethod::Strict);
    let mut executor = Executor::new(&directives);
    for from in ["", " FROM postings"] {
        let sql = format!("SELECT balance{from} WHERE currency = 'X'");
        let result = executor.execute(&parse(&sql).unwrap()).unwrap();
        let snapshots: Vec<_> = result
            .rows
            .iter()
            .map(|row| match &row[0] {
                Value::Inventory(inv) => inv
                    .positions()
                    .filter(|p| !p.is_empty())
                    .collect::<Vec<_>>(),
                _ => panic!("missing balance"),
            })
            .collect();
        assert_eq!(
            snapshots.iter().map(Vec::len).collect::<Vec<_>>(),
            [1, 2, 1]
        );
        assert_eq!(snapshots[0][0].units.number, d("10"));
        assert_eq!(snapshots[2][0].units.number, d("6"));
        assert_eq!(snapshots[2][0].cost.as_ref().unwrap().number, d("105"));
        assert!(
            std::ptr::eq(snapshots[0][0], snapshots[1][0]),
            "{sql} copied the first lot"
        );
    }
}

#[test]
fn an_ordinary_sale_after_a_merge_reduces_the_undated_lot() {
    let source = TWO_BUYS_ONE_SALE
        .replace("AVERAGE", "FIFO")
        .replace("{}", "{*}");
    let directives = booked(
        &format!(
            r#"{source}
2021-01-06 * "new purchase"
  Assets:Stock  2 X {{115 USD}}
  Assets:Cash
2021-01-07 * "ordinary sale"
  Assets:Stock  -1 X {{}}
  Assets:Cash
"#
        ),
        BookingMethod::Strict,
    );
    let expected = vec![(d("2"), d("115")), (d("5"), d("105"))];
    for sql in [
        "SELECT last(balance) WHERE currency = 'X'",
        "SELECT last(balance) FROM postings WHERE currency = 'X'",
        "SELECT sum(position) WHERE currency = 'X'",
    ] {
        assert_eq!(
            lots(&directives, BookingMethod::Strict, sql),
            expected,
            "{sql}"
        );
    }
}

//! Lot selection requires exact products at every input scale.
use rustledger_booking::{BookingEngine, BookingError, cost_number_weight};
use rustledger_core::dec;
use rustledger_core::{
    Amount, BookingMethod, Cost, CostNumber, CostSpec, NaiveDate, Number, Posting, Transaction,
    naive_date,
};

const LOTS: &str = "Assets:Account1";
const CASH: &str = "Assets:Other";

fn day(year: i32, month: u32, day: u32) -> NaiveDate {
    naive_date(year, month, day).expect("a valid date")
}

/// Exact basis per unit.
fn share(total: Number, units: Number) -> Number {
    total.checked_div(units).expect("representable")
}

fn spec(number: Option<CostNumber>) -> CostSpec {
    CostSpec {
        origin: None,
        number,
        currency: Some("USD".into()),
        date: None,
        label: None,
        merge: false,
    }
}

/// `{{total USD}}`.
fn total(total: Number) -> CostSpec {
    spec(Some(CostNumber::Total { value: total }))
}

/// `{per_unit USD}`.
fn per_unit(value: Number) -> CostSpec {
    spec(Some(CostNumber::PerUnit { value }))
}

/// A transaction moving `units` HOOL at `cost` against `cash` USD.
fn txn(date: NaiveDate, units: Number, cost: CostSpec, cash: Number) -> Transaction {
    let mut lots = Posting::new(LOTS, Amount::new(units, "HOOL"));
    lots.cost = Some(Box::new(cost));
    Transaction::new(date, "t")
        .with_synthesized_posting(lots)
        .with_synthesized_posting(Posting::new(CASH, Amount::new(cash, "USD")))
}

/// `units` HOOL bought for `{{total USD}}`.
fn buy(date: NaiveDate, units: Number, cost: Number) -> Transaction {
    txn(date, units, total(cost.clone()), -cost)
}

fn engine(method: BookingMethod, on: bool) -> BookingEngine {
    BookingEngine::with_method(method).with_total_cost_lot_matching(on)
}

/// Book, interpolate and apply each transaction in turn, handing back the
/// booked transactions, or the first failure.
fn run(engine: &mut BookingEngine, txns: &[Transaction]) -> Result<Vec<Transaction>, BookingError> {
    txns.iter()
        .map(|t| {
            let mut t = t.clone();
            engine.book_interpolate_apply(&mut t)?;
            Ok(t)
        })
        .collect()
}

/// The booked cost number of the `index`th posting on the lot account.
fn booked_number(txn: &Transaction, index: usize) -> CostNumber {
    txn.postings
        .iter()
        .filter(|p| p.account.as_str() == LOTS)
        .nth(index)
        .and_then(|p| p.cost.as_deref())
        .and_then(|c| c.number.clone())
        .expect("a booked lot posting")
}

/// The booked cost (without the number) of the first lot posting.
fn booked_lot(txn: &Transaction) -> (Option<NaiveDate>, Option<String>) {
    let cost = txn
        .postings
        .iter()
        .find(|p| p.account.as_str() == LOTS)
        .and_then(|p| p.cost.as_deref())
        .expect("a booked lot posting");
    (cost.date, cost.label.clone())
}

/// The account's lots as `(units, per-unit cost, date)`, in slot order.
fn lots(engine: &BookingEngine) -> Vec<(Number, Number, Option<NaiveDate>)> {
    engine
        .inventory(&LOTS.into())
        .map(|inv| {
            inv.positions()
                .filter(|p| !p.is_empty())
                .map(|p| {
                    let cost = p.cost.as_ref().expect("held at cost");
                    (p.units.number.clone(), cost.number.clone(), cost.date)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn inventory_error(err: &BookingError) -> &rustledger_core::BookingError {
    match err {
        BookingError::Inventory(e) => &e.error,
        other => panic!("expected an inventory error, got {other:?}"),
    }
}

/// What a booked lot posting weighs, by the canonical weight.
fn weight(txn: &Transaction, index: usize) -> Number {
    let posting = txn
        .postings
        .iter()
        .filter(|p| p.account.as_str() == LOTS)
        .nth(index)
        .expect("a lot posting");
    let units = posting.amount().expect("booked units").number.clone();
    cost_number_weight(units, &booked_number(txn, index))
}

#[test]
fn no_nearby_lot_can_satisfy_an_inexact_total() {
    let date = day(2015, 10, 1);
    for method in [
        BookingMethod::Strict,
        BookingMethod::StrictWithSize,
        BookingMethod::Fifo,
        BookingMethod::Lifo,
        BookingMethod::Hifo,
    ] {
        for flag in [false, true] {
            let mut e = engine(method, flag);
            run(
                &mut e,
                &[
                    buy(date, dec!(1), dec!(99.996)),
                    buy(day(2015, 10, 2), dec!(1), dec!(100.004)),
                ],
            )
            .unwrap();
            let before = lots(&e);
            for n in [
                "100",
                "100.00",
                "100.001",
                "100.00400000000000000000000000001",
                "99.99599999999999999999999999999",
            ] {
                let n: Number = n.parse().unwrap();
                for cost in [
                    total(n.clone()),
                    per_unit(n.clone()),
                    spec(Some(CostNumber::Compound {
                        per_unit: Number::ZERO,
                        total: n.clone(),
                    })),
                ] {
                    let sale = txn(day(2015, 11, 1), dec!(-1), cost, n.clone());
                    assert!(run(&mut e, &[sale]).is_err(), "{method:?} {flag} {n}");
                    assert_eq!(lots(&e), before);
                }
            }
            let sale = txn(
                day(2015, 11, 1),
                dec!(-1),
                total(dec!(100.004)),
                dec!(100.004),
            );
            let booked = run(&mut e, &[sale]).unwrap();
            assert_eq!(booked_lot(&booked[0]).0, Some(day(2015, 10, 2)));
            assert_eq!(weight(&booked[0], 0), dec!(-100.004));
            assert_eq!(lots(&e), vec![(dec!(1), dec!(99.996), Some(date))]);
        }
    }
}

#[test]
fn fractional_partial_sales_keep_the_exact_basis_and_remainder() {
    for flag in [false, true] {
        let mut e = engine(BookingMethod::Strict, flag);
        let start = day(2015, 10, 1);
        let end = day(2015, 10, 2);
        run(&mut e, &[buy(start, dec!(1.234), dec!(123.45))]).unwrap();
        let unit = share(dec!(123.45), dec!(1.234));
        let bad = txn(end, dec!(-1), total(dec!(100.04)), dec!(100.04));
        assert!(run(&mut e, &[bad]).is_err());
        let mut wrong_date = total(unit.clone());
        wrong_date.date = Some(end);
        assert!(run(&mut e, &[txn(end, dec!(-1), wrong_date, unit.clone())]).is_err());
        let mut wrong_label = total(unit.clone());
        wrong_label.label = Some("missing".into());
        assert!(run(&mut e, &[txn(end, dec!(-1), wrong_label, unit.clone())]).is_err());
        let mut sale = txn(end, dec!(-1), total(unit.clone()), dec!(123.45));
        sale = sale.with_synthesized_posting(
            Posting::new(LOTS, Amount::new(dec!(-0.234), "HOOL")).with_cost(per_unit(unit.clone())),
        );
        let booked = run(&mut e, &[sale]).unwrap();
        assert_eq!(weight(&booked[0], 0), -unit);
        assert_eq!(weight(&booked[0], 0) + weight(&booked[0], 1), dec!(-123.45));
        assert!(lots(&e).is_empty());
    }
}

#[test]
fn equal_prices_leave_the_lot_choice_to_the_booking_method() {
    let first = day(2015, 10, 1);
    let second = day(2015, 10, 2);
    for (method, chosen) in [(BookingMethod::Fifo, first), (BookingMethod::Lifo, second)] {
        let mut e = engine(method, true);
        let booked = run(
            &mut e,
            &[
                buy(first, dec!(1), dec!(100)),
                buy(second, dec!(1), dec!(100)),
                txn(day(2015, 10, 3), dec!(-1), total(dec!(100.000)), dec!(100)),
            ],
        )
        .unwrap();
        assert_eq!(booked_lot(&booked[2]).0, Some(chosen));
    }
}

#[test]
fn test_total_cost_lot_matching_no_lot_within_a_unit_of_the_total() {
    let ledger = [
        buy(day(2015, 10, 1), dec!(1.234), dec!(123.45)),
        // The lot's share comes to 100.0405…; 100.06 is nearly two cents off.
        txn(
            day(2015, 10, 2),
            dec!(-1),
            total(dec!(100.06)),
            dec!(100.06),
        ),
    ];
    let mut on = engine(BookingMethod::Strict, true);
    let err = run(&mut on, &ledger).expect_err("no lot within a cent of 100.06");
    assert!(matches!(
        inventory_error(&err),
        rustledger_core::BookingError::NoMatchingLot { .. }
    ));
    assert_eq!(lots(&on).len(), 1);
}
#[test]
fn test_total_cost_lot_matching_keeps_total_out_of_lot_identity() {
    let ledger = [
        buy(day(2015, 6, 25), dec!(1), dec!(100.00)),
        buy(day(2015, 6, 25), dec!(2), dec!(200.00)),
        txn(
            day(2015, 10, 2),
            dec!(-1),
            total(dec!(100.00)),
            dec!(100.00),
        ),
    ];
    let mut on = engine(BookingMethod::Strict, true);
    let booked = run(&mut on, &ledger).expect("indistinguishable lots");
    let sold = booked_number(&booked[2], 0);
    assert_eq!(sold.per_unit(), Some(dec!(100)));
    assert_eq!(booked_lot(&booked[2]), (Some(day(2015, 6, 25)), None));
    let identity = Cost::new(dec!(100), "USD").with_date(day(2015, 6, 25));
    let held: Vec<(Number, Cost)> = on
        .inventory(&LOTS.into())
        .expect("the account")
        .positions()
        .filter(|p| !p.is_empty())
        .map(|p| (p.units.number.clone(), p.cost.clone().expect("at cost")))
        .collect();
    assert_eq!(held, vec![(dec!(2), identity)]);
}

/// The spec's other fields still filter: a label names its lot even when
/// another lot is closer to the stated total.
#[test]
fn test_total_cost_lot_matching_respects_the_label() {
    let labeled = |date, units, cost: Number, label: &str| {
        txn(
            date,
            units,
            CostSpec {
                label: Some(label.to_string()),
                ..total(cost.clone())
            },
            -cost,
        )
    };
    let ledger = [
        labeled(day(2015, 6, 25), dec!(3), dec!(988.49), "a"),
        labeled(day(2015, 6, 25), dec!(4), dec!(1317.98), "b"),
        txn(
            day(2015, 10, 2),
            dec!(-1),
            CostSpec {
                label: Some("b".to_string()),
                ..total(dec!(329.495))
            },
            dec!(329.495),
        ),
    ];
    let mut on = engine(BookingMethod::Strict, true);
    let booked = run(&mut on, &ledger).expect("the labeled lot");
    assert_eq!(booked_number(&booked[2], 0).per_unit(), Some(dec!(329.495)));
    assert_eq!(booked_lot(&booked[2]).1.as_deref(), Some("b"));
}
#[test]
fn test_total_cost_lot_matching_leaves_average_and_none_alone() {
    let ledger = [
        buy(day(2015, 10, 1), dec!(1.234), dec!(123.45)),
        txn(
            day(2015, 10, 2),
            dec!(-1),
            total(dec!(100.04)),
            dec!(100.04),
        ),
    ];
    for method in [BookingMethod::Average, BookingMethod::None] {
        let mut on = engine(method, true);
        let mut off = engine(method, false);
        let a = run(&mut on, &ledger);
        let b = run(&mut off, &ledger);
        assert_eq!(format!("{a:?}"), format!("{b:?}"), "{method:?}");
        assert_eq!(lots(&on), lots(&off), "{method:?}");
    }
}
